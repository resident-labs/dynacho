use nacho_contracts::services;
use nacho_contracts::storage::KvListRes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::boxed_tools::StreamTerminal;
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{
    JOB_PREFIX, NAMESPACE, background_key, background_prefix, job_key, terminal_key, wake_key,
};
use crate::shell::{self, Place};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopNote {
    GroupUnverified,
}

impl StopNote {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::GroupUnverified => {
                "The job process group was already gone or could not be verified; no signal was sent by the final probe."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum JobState {
    Launching,
    Running,
    Stopping,
    Done,
    Failed,
    Cancelled,
    Lost,
}

impl JobState {
    pub(crate) fn active(self) -> bool {
        self.in_flight() || self == Self::Stopping
    }

    pub(crate) fn in_flight(self) -> bool {
        matches!(self, Self::Launching | Self::Running)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Launching => "launching",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Lost => "lost",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobKind {
    #[default]
    Workspace,
    BoxedScript,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LaunchSpec {
    pub cwd: Option<String>,
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boxed_tool_exclusions: Option<Vec<String>>,
}

impl LaunchSpec {
    pub(crate) fn boxed_exclusions(&self, kind: JobKind) -> Result<Option<&[String]>, HostError> {
        match (kind, self.boxed_tool_exclusions.as_deref()) {
            (JobKind::Workspace, _) => Ok(None),
            (JobKind::BoxedScript, Some(exclusions)) => Ok(Some(exclusions)),
            (JobKind::BoxedScript, None) => Err(HostError::new(
                "boxed_tools_policy_missing",
                "This boxed script cannot be launched without its original tool restrictions.",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamTail {
    pub text: String,
    #[serde(default)]
    pub start_offset: u64,
    #[serde(default)]
    pub output_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedTerminal {
    pub terminal: StreamTerminal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<StreamTail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Job {
    pub id: String,
    pub session_id: String,
    pub command: String,
    pub description: String,
    pub started_ms: i64,
    pub state: JobState,
    pub exit_code: Option<i32>,
    pub dir: Option<String>,
    #[serde(rename = "background")]
    pub wake_on_completion: bool,
    pub woken: bool,
    pub timeout_ms: Option<i64>,
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_note: Option<StopNote>,
    pub ended_ms: Option<i64>,
    pub read_offset: usize,
    pub polls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<LaunchSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_ms: Option<i64>,
    #[serde(default)]
    pub kind: JobKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_tail: Option<StreamTail>,
}

impl Job {
    pub(crate) fn wait_event(
        &self,
        transition: dyna_session_contracts::JobWaitTransition,
    ) -> dyna_session_contracts::JobWait {
        dyna_session_contracts::JobWait {
            session_id: self.session_id.clone(),
            id: self.id.clone(),
            label: self.label().to_owned(),
            transition,
            waiting: false,
        }
    }

    pub(crate) fn is_legacy_local(&self) -> bool {
        self.dir.is_some() && self.sandbox_service.as_deref().is_none_or(str::is_empty)
    }

    pub(crate) fn place(&self) -> Option<Place<'_>> {
        let service = self
            .sandbox_service
            .as_deref()
            .filter(|service| !service.is_empty())?;
        Some(Place {
            service,
            session_id: &self.session_id,
            cwd: None,
        })
    }

    pub(crate) fn label(&self) -> &str {
        if self.description.trim().is_empty() {
            &self.command
        } else {
            &self.description
        }
    }

    pub(crate) fn launch_expiry_ms(&self) -> i64 {
        self.launch_ms
            .unwrap_or(self.started_ms)
            .saturating_add(crate::manifest::LAUNCH_WINDOW_MS)
    }

    pub(crate) fn launch_expired(&self, probe_start_ms: i64) -> bool {
        probe_start_ms
            > self
                .launch_expiry_ms()
                .saturating_add(crate::manifest::LAUNCH_CLOCK_SKEW_MS)
    }

    pub(crate) fn can_launch(&self, resumed: bool) -> bool {
        self.state == JobState::Launching
            && self.wake_on_completion == resumed
            && self.dir.is_none()
            && self.launch.is_some()
    }

    pub(crate) fn timed_out(&self, now_ms: i64) -> bool {
        self.timeout_ms
            .is_some_and(|limit| now_ms - self.started_ms >= limit)
    }
}

pub(crate) async fn get_job(host: &dyn Host, id: &str) -> Result<Option<Job>, HostError> {
    let res: Value = call_json(
        host,
        services::STORAGE,
        "kv_get",
        &json!({ "namespace": NAMESPACE, "key": job_key(id) }),
    )
    .await?;
    match res.get("value") {
        Some(value) if !value.is_null() => decode(value.clone()).map(Some),
        _ => Ok(None),
    }
}

pub(crate) async fn put_job(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let value = serde_json::to_value(job)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    call_void(
        host,
        services::STORAGE,
        "kv_put",
        &json!({ "namespace": NAMESPACE, "key": job_key(&job.id), "value": value }),
    )
    .await
}

pub(crate) async fn insert_job(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let _hold = host.gate().hold().await;
    put_job(host, job).await?;
    if job.kind == JobKind::Workspace && job.can_launch(false) {
        host.pending_ensures().start(host, &job.id, &job.session_id);
    }
    Ok(())
}

pub(crate) async fn update<R>(
    host: &dyn Host,
    id: &str,
    mutate: impl FnOnce(&mut Job) -> Option<R>,
) -> Result<Option<R>, HostError> {
    let _hold = host.gate().hold().await;
    let Some(mut job) = get_job(host, id).await? else {
        return Ok(None);
    };
    let Some(out) = mutate(&mut job) else {
        return Ok(None);
    };
    put_job(host, &job).await?;
    Ok(Some(out))
}

pub(crate) async fn begin_background(
    host: &dyn Host,
    id: &str,
) -> Result<Option<JobState>, HostError> {
    let (job, moved, waited) = {
        let _hold = host.gate().hold().await;
        let Some(mut job) = get_job(host, id).await? else {
            return Ok(None);
        };
        if !job.state.in_flight() {
            return Ok(None);
        }
        let moved = !job.wake_on_completion;
        if moved {
            job.wake_on_completion = true;
            put_job(host, &job).await?;
            crate::activity::append(host, &job, crate::activity::background_text(&job)).await;
        }
        let waited = host
            .job_wait(job.wait_event(dyna_session_contracts::JobWaitTransition::Background))
            .await;
        (job, moved, waited)
    };
    if moved {
        crate::activity::notify_background(host, &job).await;
    }
    waited?;
    Ok(Some(job.state))
}

pub(crate) struct End<'a> {
    pub state: JobState,
    pub code: Option<i32>,
    pub cause: Option<&'a str>,
    pub stop_note: Option<StopNote>,
    pub ended_ms: Option<i64>,
    pub error: Option<&'a str>,
}

pub(crate) async fn persist_stream_tail(
    host: &dyn Host,
    id: &str,
    tail: Option<StreamTail>,
) -> Result<(), HostError> {
    let _ = update(host, id, |job| {
        job.stream_tail = tail;
        Some(())
    })
    .await?;
    Ok(())
}

async fn kv_exists(host: &dyn Host, key: &str) -> Result<bool, HostError> {
    let res: Value = call_json(
        host,
        services::STORAGE,
        "kv_get",
        &json!({ "namespace": NAMESPACE, "key": key }),
    )
    .await?;
    Ok(res.get("value").is_some_and(|v| !v.is_null()))
}

async fn kv_put_key(host: &dyn Host, key: &str, value: Value) -> Result<(), HostError> {
    call_void(
        host,
        services::STORAGE,
        "kv_put",
        &json!({ "namespace": NAMESPACE, "key": key, "value": value }),
    )
    .await
}

pub(crate) async fn begin_boxed_background(
    host: &dyn Host,
    id: &str,
) -> Result<Option<JobState>, HostError> {
    let (job, wrote) = {
        let _hold = host.gate().hold().await;
        let Some(job) = get_job(host, id).await? else {
            return Ok(None);
        };
        if !job.state.in_flight() || has_terminal(host, id).await? {
            return Ok(None);
        }
        if has_background_key(host, &job.session_id, id).await? {
            (job, false)
        } else {
            write_background_key(host, &job.session_id, id).await?;
            (job, true)
        }
    };
    if wrote {
        crate::activity::append(host, &job, crate::activity::background_text(&job)).await;
        crate::activity::notify_background(host, &job).await;
    }
    Ok(Some(job.state))
}

pub(crate) async fn pending_background_count(
    host: &dyn Host,
    session_id: &str,
) -> Result<usize, HostError> {
    let prefix = background_prefix(session_id);
    let res: KvListRes = call_json(
        host,
        services::STORAGE,
        "kv_list",
        &json!({ "namespace": NAMESPACE, "prefix": prefix }),
    )
    .await?;
    let mut count = 0usize;
    for entry in res.entries {
        let Some(run_id) = entry.key.strip_prefix(&prefix).filter(|id| !id.is_empty()) else {
            return Err(HostError::new(
                "storage",
                format!("malformed background key '{}'", entry.key),
            ));
        };
        if !has_terminal(host, run_id).await? && has_background_key(host, session_id, run_id).await? {
            count += 1;
        }
    }
    Ok(count)
}

pub(crate) async fn write_terminal_once(
    host: &dyn Host,
    id: &str,
    record: &PersistedTerminal,
) -> Result<PersistedTerminal, HostError> {
    let _hold = host.gate().hold().await;
    if let Some(existing) = read_terminal(host, id).await? {
        return Ok(existing);
    }
    kv_put_key(host, &terminal_key(id), encode(record)?).await?;
    Ok(record.clone())
}

pub(crate) async fn read_terminal(
    host: &dyn Host,
    id: &str,
) -> Result<Option<PersistedTerminal>, HostError> {
    let res: Value = call_json(
        host,
        services::STORAGE,
        "kv_get",
        &json!({ "namespace": NAMESPACE, "key": terminal_key(id) }),
    )
    .await?;
    match res.get("value") {
        Some(value) if !value.is_null() => decode(value.clone()).map(Some),
        _ => Ok(None),
    }
}

pub(crate) async fn has_terminal(host: &dyn Host, id: &str) -> Result<bool, HostError> {
    Ok(read_terminal(host, id).await?.is_some())
}

pub(crate) async fn write_background_key(
    host: &dyn Host,
    session_id: &str,
    id: &str,
) -> Result<(), HostError> {
    kv_put_key(host, &background_key(session_id, id), json!(true)).await
}

pub(crate) async fn has_background_key(
    host: &dyn Host,
    session_id: &str,
    id: &str,
) -> Result<bool, HostError> {
    kv_exists(host, &background_key(session_id, id)).await
}

pub(crate) async fn write_wake_key(host: &dyn Host, id: &str) -> Result<(), HostError> {
    kv_put_key(host, &wake_key(id), json!(true)).await
}

pub(crate) async fn has_wake_key(host: &dyn Host, id: &str) -> Result<bool, HostError> {
    kv_exists(host, &wake_key(id)).await
}

pub(crate) async fn finish(
    host: &dyn Host,
    id: &str,
    end: End<'_>,
) -> Result<Option<Job>, HostError> {
    finish_if(host, id, end, |row| row.state.in_flight()).await
}

pub(crate) async fn finish_if(
    host: &dyn Host,
    id: &str,
    end: End<'_>,
    applies: impl FnOnce(&Job) -> bool,
) -> Result<Option<Job>, HostError> {
    let now = host.now_ms();
    let finished = update(host, id, |job| {
        if !job.state.active() || !applies(job) {
            return None;
        }
        job.state = end.state;
        job.exit_code = end.code;
        job.cause = end.cause.map(str::to_owned);
        job.stop_note = end.stop_note;
        if let Some(error) = end.error {
            job.error = Some(error.to_owned());
        }
        job.ended_ms = Some(end.ended_ms.unwrap_or(now).max(job.started_ms));
        Some(job.clone())
    })
    .await?;
    if let Some(job) = &finished {
        crate::boxed_tools::revoke(host, job);
    }
    Ok(finished)
}

pub(crate) async fn list_jobs(host: &dyn Host) -> Result<Vec<Job>, HostError> {
    let res: Value = call_json(
        host,
        services::STORAGE,
        "kv_list",
        &json!({ "namespace": NAMESPACE, "prefix": JOB_PREFIX }),
    )
    .await?;
    let entries = res["entries"].as_array().cloned().unwrap_or_default();
    let mut jobs: Vec<Job> = entries
        .into_iter()
        .filter_map(|entry| decode(entry["value"].clone()).ok())
        .collect();
    jobs.sort_by_key(|job| job.started_ms);
    Ok(jobs)
}

pub(crate) async fn session_jobs(host: &dyn Host, session_id: &str) -> Result<Vec<Job>, HostError> {
    let mut jobs = list_jobs(host).await?;
    jobs.retain(|job| job.session_id == session_id);
    Ok(jobs)
}

pub(crate) async fn delete_job(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    {
        let _hold = host.gate().hold().await;
        if !matches!(get_job(host, &job.id).await?, Some(current) if !current.state.active()) {
            return Ok(());
        }
        if job.kind == JobKind::BoxedScript {
            call_void(
                host,
                services::STORAGE,
                "kv_delete",
                &json!({ "namespace": NAMESPACE, "key": background_key(&job.session_id, &job.id) }),
            )
            .await?;
        }
        call_void(
            host,
            services::STORAGE,
            "kv_delete",
            &json!({ "namespace": NAMESPACE, "key": job_key(&job.id) }),
        )
        .await?;
    }
    if job.kind == JobKind::BoxedScript {
        host.boxed_runs().purge(&job.session_id, &job.id);
        for key in [terminal_key(&job.id), wake_key(&job.id)] {
            let _ = call_void(
                host,
                services::STORAGE,
                "kv_delete",
                &json!({ "namespace": NAMESPACE, "key": key }),
            )
            .await;
        }
    } else if let (Some(dir), Some(place)) = (&job.dir, job.place()) {
        shell::remove(host, place, dir).await;
    }
    Ok(())
}

pub(crate) async fn prune_finished(host: &dyn Host, session_id: &str) -> Result<(), HostError> {
    let finished: Vec<Job> = session_jobs(host, session_id)
        .await?
        .into_iter()
        .filter(|job| !job.state.active())
        .collect();
    let mut excess = finished
        .len()
        .saturating_sub(crate::manifest::KEEP_FINISHED - 1);
    for job in finished {
        if excess == 0 {
            break;
        }
        let awaiting_wake = if job.kind == JobKind::BoxedScript {
            has_background_key(host, &job.session_id, &job.id).await?
                && !has_wake_key(host, &job.id).await?
        } else {
            job.wake_on_completion && !job.woken
        };
        if awaiting_wake {
            continue;
        }
        delete_job(host, &job).await?;
        excess -= 1;
    }
    Ok(())
}
