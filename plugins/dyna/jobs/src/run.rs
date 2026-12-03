use std::future::Future;

use dyna_session_contracts::{
    InterruptPendingReq, InterruptPendingRes, METHOD_INTERRUPT_PENDING, SESSION_INBOX,
};
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::{FOREGROUND_MS, MAX_RUNNING, RESULT_TAIL, SLICE_SECS, TIMEOUT_CAP_MS};
use crate::poll::{capped, poll_interval, schedule};
use crate::shell::{self, ExitInfo, Place, Slice};
use crate::state::JobsState;
use crate::store::{
    End, Job, JobState, finish, get_job, insert_job, prune_finished, session_jobs, update,
};
use crate::text::{format_duration, tail_lossy};

#[derive(Deserialize)]
pub(crate) struct RunArgs {
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) timeout_ms: Option<i64>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
}

pub(crate) struct RunSpec<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) require_sandbox: bool,
    pub(crate) args: RunArgs,
    pub(crate) script: Option<String>,
}

#[derive(Deserialize)]
struct SessionProject {
    project: Option<ProjectRoot>,
}

#[derive(Deserialize)]
struct ProjectRoot {
    root_path: String,
}

pub(crate) fn result(
    ok: bool,
    summary: String,
    output: String,
    exit_code: Option<i32>,
) -> InvokeToolRes {
    InvokeToolRes {
        ok,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("local".to_owned()),
        exit_code,
    }
}

async fn project_root(host: &dyn Host, session_id: &str) -> Result<String, HostError> {
    let found: SessionProject = call_json(
        host,
        nacho_contracts::services::PROJECTS,
        "get_session_project",
        &json!({ "session_id": session_id }),
    )
    .await?;
    found
        .project
        .map(|project| project.root_path)
        .ok_or_else(|| {
            HostError::new(
                "no_project",
                "this session has no project, so there is no directory to run the command in",
            )
        })
}

pub(crate) async fn check_capacity(host: &dyn Host, session_id: &str) -> Result<(), HostError> {
    let running = session_jobs(host, session_id)
        .await?
        .iter()
        .filter(|job| job.state.active())
        .count();
    if running >= MAX_RUNNING {
        return Err(HostError::new(
            "too_many_jobs",
            format!(
                "{MAX_RUNNING} jobs are already running for this session; wait for one to end or cancel one"
            ),
        ));
    }
    prune_finished(host, session_id).await
}

pub(crate) async fn run_command(
    state: &JobsState,
    host: &dyn Host,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: RunArgs = decode(arguments)?;
    if args.command.trim().is_empty() {
        return Err(HostError::new("invalid", "command must not be empty"));
    }
    run_job(
        state,
        host,
        RunSpec {
            session_id,
            require_sandbox: false,
            args,
            script: None,
        },
    )
    .await
}

pub(crate) async fn run_job(
    state: &JobsState,
    host: &dyn Host,
    spec: RunSpec<'_>,
) -> Result<InvokeToolRes, HostError> {
    let RunSpec {
        session_id,
        require_sandbox,
        args,
        script,
    } = spec;
    check_capacity(host, session_id).await?;
    let started_ms = host.now_ms();
    let mut job = Job {
        id: state.next_id(started_ms),
        session_id: session_id.to_owned(),
        command: args.command,
        description: args.description.unwrap_or_default(),
        started_ms,
        state: JobState::Launching,
        exit_code: None,
        dir: None,
        background: false,
        woken: false,
        timeout_ms: args.timeout_ms.map(|ms| ms.clamp(1, TIMEOUT_CAP_MS)),
        cause: None,
        ended_ms: None,
        read_offset: 0,
        polls: 0,
        sandbox_service: None,
    };
    insert_job(host, &job).await?;
    let dir = format!("/tmp/dyna-jobs/{}", job.id);
    match launch(
        host,
        &mut job,
        &dir,
        require_sandbox,
        args.cwd.as_deref(),
        script.as_deref(),
    )
    .await
    {
        Ok(false) => return Ok(cancelled_result()),
        Ok(true) => {}
        Err(error) => {
            let failed = finish(
                host,
                &job.id,
                End {
                    state: JobState::Failed,
                    code: None,
                    cause: Some("launch"),
                    ended_ms: None,
                },
            )
            .await?;
            let Some(failed) = failed else {
                return Ok(cancelled_result());
            };
            if let Some(dir) = &failed.dir {
                shell::kill(host, failed.place(), dir).await;
            }
            return Err(error);
        }
    }
    let mut response = wait_foreground(host, &job, &dir).await?;
    if job.sandbox_service.is_some() {
        response.backend_used = Some("sandbox".to_owned());
    }
    Ok(response)
}

async fn launch(
    host: &dyn Host,
    job: &mut Job,
    dir: &str,
    require_sandbox: bool,
    cwd: Option<&str>,
    script: Option<&str>,
) -> Result<bool, HostError> {
    #[cfg(any(feature = "native", test))]
    if require_sandbox || crate::sandbox::is_bound(host, &job.session_id).await? {
        job.sandbox_service = Some(crate::sandbox::ensure(host, &job.session_id).await?);
    }
    #[cfg(not(any(feature = "native", test)))]
    let _ = require_sandbox;
    let root;
    let place = if let Some(service) = job.sandbox_service.as_deref() {
        Place::Sandbox {
            service,
            session_id: &job.session_id,
            cwd,
        }
    } else {
        root = project_root(host, &job.session_id).await?;
        Place::Local(&root)
    };
    // Publish the launch location before the first command can run. A Stop during
    // readiness marks the reservation cancelled and prevents publication/launch.
    if update(host, &job.id, |row| {
        (row.state == JobState::Launching && !row.background).then(|| {
            row.dir = Some(dir.to_owned());
            row.sandbox_service.clone_from(&job.sandbox_service);
        })
    })
    .await?
    .is_none()
    {
        return Ok(false);
    }
    shell::start(host, place, dir, script.unwrap_or(&job.command)).await?;
    Ok(update(host, &job.id, |row| {
        (row.state == JobState::Launching && !row.background).then(|| row.state = JobState::Running)
    })
    .await?
    .is_some())
}

async fn interrupted(host: &dyn Host, session_id: &str) -> Option<String> {
    let req = InterruptPendingReq {
        session_id: session_id.to_owned(),
    };
    let res: InterruptPendingRes = call_json(host, SESSION_INBOX, METHOD_INTERRUPT_PENDING, &req)
        .await
        .ok()?;
    if res.pending { res.reason } else { None }
}

fn foreground_deadline(job: &Job) -> i64 {
    job.started_ms + job.timeout_ms.unwrap_or(FOREGROUND_MS).min(FOREGROUND_MS)
}

async fn within<T>(remaining_ms: u64, work: impl Future<Output = T>) -> Option<T> {
    #[cfg(any(feature = "native", test))]
    {
        tokio::time::timeout(std::time::Duration::from_millis(remaining_ms), work)
            .await
            .ok()
    }
    #[cfg(not(any(feature = "native", test)))]
    {
        let _ = remaining_ms;
        Some(work.await)
    }
}

async fn expired(
    host: &dyn Host,
    job: &Job,
    now_ms: i64,
    dir: &str,
) -> Option<Result<InvokeToolRes, HostError>> {
    if job.timed_out(now_ms) {
        return Some(timed_out(host, job, dir).await);
    }
    if now_ms - job.started_ms >= FOREGROUND_MS {
        return Some(background(host, job, None).await);
    }
    None
}

async fn wait_foreground(
    host: &dyn Host,
    job: &Job,
    dir: &str,
) -> Result<InvokeToolRes, HostError> {
    loop {
        if !get_job(host, &job.id)
            .await?
            .is_some_and(|row| row.state == JobState::Running)
        {
            return Ok(cancelled_result());
        }
        let now = host.now_ms();
        if let Some(res) = expired(host, job, now, dir).await {
            return res;
        }
        let remaining = u64::try_from(foreground_deadline(job) - now).unwrap_or(0);
        let outcome = within(remaining, foreground_check(host, job, dir, remaining)).await;
        match outcome {
            None if job.timeout_ms.is_some_and(|ms| ms <= FOREGROUND_MS) => {
                return timed_out(host, job, dir).await;
            }
            None => return background(host, job, None).await,
            Some(Ok(Foreground::Waiting)) => {}
            Some(Ok(Foreground::StepAside(who))) => return background(host, job, Some(&who)).await,
            Some(Ok(Foreground::Cancelled)) => return cancelled(host, job).await,
            Some(Ok(Foreground::Exited(info, output))) => {
                return exited(host, job, info, output).await;
            }
            Some(Err(_)) => return background(host, job, None).await,
        }
    }
}

enum Foreground {
    Waiting,
    StepAside(String),
    Cancelled,
    Exited(ExitInfo, String),
}

async fn foreground_check(
    host: &dyn Host,
    job: &Job,
    dir: &str,
    ms: u64,
) -> Result<Foreground, HostError> {
    if let Some(who) = interrupted(host, &job.session_id).await {
        return Ok(Foreground::StepAside(who));
    }
    let slice = ms.div_ceil(1000).clamp(1, SLICE_SECS);
    match shell::wait_slice(host, job.place(), dir, &job.session_id, slice).await? {
        Slice::Waiting => Ok(Foreground::Waiting),
        Slice::Cancelled => Ok(Foreground::Cancelled),
        Slice::Exited(info, output) => Ok(Foreground::Exited(info, format_output(dir, &output))),
    }
}

async fn cancelled(host: &dyn Host, job: &Job) -> Result<InvokeToolRes, HostError> {
    crate::manage::cancel(host, &job.id, true).await?;
    Ok(cancelled_result())
}

fn cancelled_result() -> InvokeToolRes {
    let text = "Command cancelled.".to_owned();
    result(false, text.clone(), text, None)
}

fn format_output(dir: &str, raw: &[u8]) -> String {
    let (shown, cut) = tail_lossy(raw, RESULT_TAIL);
    if cut {
        format!("[output cut to the last 8 KiB; full output: {dir}/out]\n{shown}")
    } else {
        shown
    }
}

async fn exited(
    host: &dyn Host,
    job: &Job,
    info: ExitInfo,
    output: String,
) -> Result<InvokeToolRes, HostError> {
    let state = if info.code == 0 {
        JobState::Done
    } else {
        JobState::Failed
    };
    let completed = finish(
        host,
        &job.id,
        End {
            state,
            code: Some(info.code),
            cause: None,
            ended_ms: info.ended_ms,
        },
    )
    .await?;
    if completed.is_none() {
        return Ok(cancelled_result());
    }
    let summary = match job.description.trim() {
        "" => format!("Command exited with code {}", info.code),
        text => text.to_owned(),
    };
    Ok(result(info.code == 0, summary, output, Some(info.code)))
}

async fn timed_out(host: &dyn Host, job: &Job, dir: &str) -> Result<InvokeToolRes, HostError> {
    let stopped = finish(
        host,
        &job.id,
        End {
            state: JobState::Failed,
            code: None,
            cause: Some("timeout"),
            ended_ms: None,
        },
    )
    .await?;
    if stopped.is_none() {
        return Ok(cancelled_result());
    }
    shell::kill(host, job.place(), dir).await;
    let lasted = format_duration(host.now_ms() - job.started_ms);
    let summary = format!("Command stopped by its timeout after {lasted}");
    let raw = shell::tail(host, job.place(), dir, RESULT_TAIL + 1).await;
    Ok(result(false, summary, format_output(dir, &raw), None))
}

async fn background(
    host: &dyn Host,
    job: &Job,
    sender: Option<&str>,
) -> Result<InvokeToolRes, HostError> {
    let moved = update(host, &job.id, |row| {
        (row.state == JobState::Running).then(|| {
            row.background = true;
        })
    })
    .await?;
    if moved.is_none() {
        return Ok(cancelled_result());
    }
    schedule(
        host,
        &job.id,
        capped(job, poll_interval(job), host.now_ms()),
    )
    .await;
    let keeps = "where it keeps running. job output reads its new output, and Dyna will wake you when it completes.";
    let text = match sender {
        None => format!("[job {}] moved to the background, {keeps}", job.id),
        Some(who) => format!(
            "[job {}] {who} sent you a message, so this command moved to the background, {keeps}",
            job.id
        ),
    };
    Ok(result(
        true,
        "Moved to the background".to_owned(),
        text,
        None,
    ))
}
