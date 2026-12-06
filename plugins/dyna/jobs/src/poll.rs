use dyna_session_contracts::{
    DeliverReq, GetNodeReq, JobCompletion, JobCompletionStatus, JobWaitTransition, METHOD_DELIVER,
    METHOD_GET_NODE, SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use serde_json::json;

use crate::boxed_tools::StreamTerminal;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manage::{request_stop, request_stop_if};
use crate::manifest::{
    GONE_RECHECK_MS, ID, POLL_LOCAL_MS, RESULT_TAIL, TOPIC_POLL, WAKE_RETRY_MS, WAKE_TAIL,
    timer_id,
};
use crate::run::{Launch, launch, launch_failed};
use crate::shell::{self, ExitInfo, Process};
use crate::store::{
    End, Job, JobKind, JobState, PersistedTerminal, StopNote, StreamTail, begin_background,
    begin_boxed_background, delete_job, finish, finish_if, get_job, has_background_key,
    has_terminal, has_wake_key, list_jobs, persist_stream_tail, read_terminal, update,
    write_terminal_once, write_wake_key,
};
use crate::text::{format_duration, tail_lossy};

pub(crate) async fn schedule(host: &dyn Host, id: &str, delay_ms: u64) {
    let req = json!({
        "timer_id": timer_id(id),
        "delay_ms": delay_ms,
        "topic": TOPIC_POLL,
        "payload": { "job_id": id },
        "owner_plugin_id": ID,
    });
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_timers(host: &dyn Host) {
    let req = json!({ "owner_plugin_id": ID });
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) fn capped(job: &Job, delay_ms: u64, now_ms: i64) -> u64 {
    match job.timeout_ms {
        Some(limit) => {
            let left = u64::try_from(limit - (now_ms - job.started_ms)).unwrap_or(0);
            delay_ms.min(left.max(50))
        }
        None => delay_ms,
    }
}

pub(crate) fn poll_interval(_job: &Job) -> u64 {
    POLL_LOCAL_MS
}

async fn reschedule(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let _ = update(host, &job.id, |row| {
        row.polls += 1;
        Some(row.polls)
    })
    .await?;
    schedule(
        host,
        &job.id,
        capped(job, poll_interval(job), host.now_ms()),
    )
    .await;
    Ok(())
}

fn notice_head(job: &Job, lasted: &str) -> String {
    match (job.state, job.cause.as_deref(), job.exit_code) {
        (state, _, _) if job.stop_note.is_some() => format!(
            "job {} {}: {}. {}",
            job.id,
            state.name(),
            job.label(),
            job.stop_note.map_or("", StopNote::message),
        ),
        (_, Some("not_submitted"), _) => {
            format!(
                "job {} did not start: the command was not submitted to the sandbox",
                job.id
            )
        }
        (_, Some("launch"), _) => format!(
            "job {} did not start: {}",
            job.id,
            job.error.as_deref().unwrap_or("the launch failed")
        ),
        (JobState::Lost, _, _) => {
            format!("job {} lost: the process is gone; output so far:", job.id)
        }
        (_, Some("cancelled"), _) => format!("job {} cancelled: {}", job.id, job.label()),
        (_, Some("timeout"), _) => format!(
            "job {} stopped by its timeout after {lasted}: {}",
            job.id,
            job.label()
        ),
        (_, _, code) => format!(
            "job {} ended, exit {}, {lasted}: {}",
            job.id,
            code.unwrap_or(-1),
            job.label()
        ),
    }
}

fn stream_notice_text(host: &dyn Host, job: &Job, lasted: &str) -> String {
    let head = if job.state == JobState::Lost {
        format!(
            "job {} lost: {}. The sandbox stream disconnected before exit was confirmed; the remote script may still be running.",
            job.id,
            job.label()
        )
    } else {
        notice_head(job, lasted)
    };
    let (tail, cut) = match host
        .boxed_runs()
        .tail_snapshot(&job.session_id, &job.id, WAKE_TAIL + 1)
    {
        Some((raw, _, truncated)) => {
            let (shown, cut) = tail_lossy(&raw, WAKE_TAIL);
            (shown, cut || truncated)
        }
        None => match job.stream_tail.as_ref() {
            Some(saved) => {
                let (shown, cut) = tail_lossy(saved.text.as_bytes(), WAKE_TAIL);
                (shown, cut || saved.output_truncated)
            }
            None => return head,
        },
    };
    if tail.is_empty() {
        return head;
    }
    if cut {
        format!("{head}\n{tail}\n[output truncated; use job output to read pages]")
    } else {
        format!("{head}\n{tail}")
    }
}

async fn notice_text(host: &dyn Host, job: &Job) -> String {
    let lasted = format_duration(job.ended_ms.unwrap_or(job.started_ms) - job.started_ms);
    if job.is_legacy_local() {
        if job.state == JobState::Lost {
            return format!(
                "job {} lost: {}. This job predates sandbox-only execution; no host process was probed or signalled, so it may still be running.",
                job.id,
                job.label()
            );
        }
        let head = notice_head(job, &lasted);
        return format!("{head}\nHistorical host output is unavailable.");
    }
    if job.kind == JobKind::BoxedScript {
        return stream_notice_text(host, job, &lasted);
    }
    let head = notice_head(job, &lasted);
    let (Some(dir), Some(place)) = (&job.dir, job.place()) else {
        return head;
    };
    let raw = shell::tail(host, place, dir, WAKE_TAIL + 1).await;
    let (tail, _) = tail_lossy(&raw, WAKE_TAIL);
    let text = format!("{head}\n{tail}\nfull output: {dir}/out");
    if matches!(job.state, JobState::Failed | JobState::Lost)
        && job.cause.as_deref() != Some("cancelled")
        && let Some(kib) = shell::free_space_kib(host, place, dir).await
    {
        return format!("{text}\nWorkspace free space: {kib} KiB");
    }
    text
}

pub(crate) async fn wake(host: &dyn Host, job: &Job) -> Result<bool, HostError> {
    let Some(fresh) = get_job(host, &job.id).await? else {
        return Ok(true);
    };
    if fresh.kind == JobKind::BoxedScript {
        if has_wake_key(host, &fresh.id).await? || !has_background_key(host, &fresh.id).await? {
            return Ok(true);
        }
    } else if fresh.woken || !fresh.wake_on_completion {
        return Ok(true);
    }
    let is_cancelled = if fresh.kind == JobKind::BoxedScript {
        fresh.state == JobState::Cancelled
    } else {
        fresh.cause.as_deref() == Some("cancelled")
    };
    let job_completion = Some(JobCompletion {
        id: fresh.id.clone(),
        status: if is_cancelled {
            JobCompletionStatus::Cancelled
        } else {
            JobCompletionStatus::Finished
        },
    });
    let should_deliver = fresh.kind == JobKind::BoxedScript
        || !is_cancelled
        || host
            .job_wait(fresh.wait_event(JobWaitTransition::Cancelled))
            .await?;
    if should_deliver {
        let req = DeliverReq {
            text: notice_text(host, &fresh).await,
            session_id: fresh.session_id,
            kind: "job".to_owned(),
            wake: true,
            immediate: true,
            dedupe_key: Some(fresh.id.clone()),
            job_completion,
            ..DeliverReq::default()
        };
        if call_void(host, SESSION_INBOX, METHOD_DELIVER, &req)
            .await
            .is_err()
        {
            return Ok(false);
        }
    }
    if fresh.kind == JobKind::BoxedScript && write_wake_key(host, &fresh.id).await.is_err() {
        return Ok(false);
    }
    update(host, &job.id, |row| (!row.woken).then(|| row.woken = true)).await?;
    Ok(true)
}

async fn wake_or_retry(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if !wake(host, job).await? {
        schedule(host, &job.id, WAKE_RETRY_MS).await;
    }
    Ok(())
}

async fn owner_closed(host: &dyn Host, session_id: &str) -> Result<bool, HostError> {
    let node: Result<SessionTreeNode, HostError> = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await;
    match node {
        Ok(node) => Ok(!node.active),
        Err(error) if error.code == "session_not_found" => Ok(true),
        Err(error) => Err(error),
    }
}

async fn settle_terminal(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if owner_closed(host, &job.session_id).await? {
        return delete_job(host, job).await;
    }
    if job.wake_on_completion && !job.woken {
        wake_or_retry(host, job).await?;
    }
    Ok(())
}

pub(crate) async fn maybe_wake_stream(host: &dyn Host, id: &str) -> Result<(), HostError> {
    let Some(row) = get_job(host, id).await? else {
        return Ok(());
    };
    if row.state.active() {
        return Ok(());
    }
    if owner_closed(host, &row.session_id).await? {
        return delete_job(host, &row).await;
    }
    if has_terminal(host, id).await?
        && has_background_key(host, id).await?
        && !has_wake_key(host, id).await?
    {
        wake_or_retry(host, &row).await?;
    }
    Ok(())
}

pub(crate) fn build_persisted_terminal(
    tail_snapshot: Option<(Vec<u8>, u64, bool)>,
    terminal: StreamTerminal,
) -> PersistedTerminal {
    let remote_truncated = matches!(
        terminal,
        StreamTerminal::Exit {
            output_truncated: true,
            ..
        }
    );
    let tail = tail_snapshot.map(|(raw, abs_start, cut)| {
        let mut lead = 0usize;
        while lead < raw.len() && (raw[lead] & 0xC0) == 0x80 {
            lead += 1;
        }
        let text = String::from_utf8_lossy(&raw[lead..]).into_owned();
        let start_offset = abs_start.saturating_add(u64::try_from(lead).unwrap_or(0));
        StreamTail {
            text,
            start_offset,
            output_truncated: cut || remote_truncated,
        }
    });
    PersistedTerminal { terminal, tail }
}

pub(crate) async fn persist_stream_terminal(
    host: &dyn Host,
    id: &str,
    record: &PersistedTerminal,
) -> Result<PersistedTerminal, HostError> {
    write_terminal_once(host, id, record).await
}

pub(crate) async fn project_stream_terminal(
    host: &dyn Host,
    id: &str,
    winning: &PersistedTerminal,
) -> Result<(), HostError> {
    let Some(row) = get_job(host, id).await? else {
        return Ok(());
    };
    if row.state.active() {
        if winning.tail.is_some() {
            persist_stream_tail(host, id, winning.tail.clone()).await?;
        }
        let (state, code, cause, error) = stream_end_fields(&row, &winning.terminal);
        let outcome = End {
            state,
            code,
            cause,
            stop_note: None,
            ended_ms: None,
            error,
        };
        let _ = finish_if(host, id, outcome, |current| current.state.active()).await?;
    }
    maybe_wake_stream(host, id).await
}

pub(crate) async fn settle_stream_terminal(
    host: &dyn Host,
    id: &str,
    record: &PersistedTerminal,
) -> Result<(), HostError> {
    let winning = persist_stream_terminal(host, id, record).await?;
    project_stream_terminal(host, id, &winning).await
}

fn stream_end_fields<'a>(
    row: &'a Job,
    terminal: &'a StreamTerminal,
) -> (JobState, Option<i32>, Option<&'a str>, Option<&'a str>) {
    match terminal {
        StreamTerminal::Exit { code: 0, .. } => (JobState::Done, Some(0), None, None),
        StreamTerminal::Exit { code, .. } => (JobState::Failed, Some(*code), None, None),
        StreamTerminal::Cancelled => (JobState::Cancelled, None, Some("cancelled"), None),
        StreamTerminal::Failed { message } => (
            JobState::Failed,
            None,
            row.cause.as_deref(),
            Some(message.as_str()),
        ),
        StreamTerminal::Disconnected => {
            let cause = match row.cause.as_deref() {
                Some("cancelled") => Some("stop_requested"),
                other => other,
            };
            (JobState::Lost, None, cause, None)
        }
        StreamTerminal::LaunchFailed(err) => (
            JobState::Failed,
            None,
            Some("launch"),
            Some(err.message.as_str()),
        ),
    }
}

async fn end(host: &dyn Host, job: &Job, how: End<'_>) -> Result<(), HostError> {
    match finish(host, &job.id, how).await? {
        Some(row) => settle_terminal(host, &row).await,
        _ => Ok(()),
    }
}

async fn ended(host: &dyn Host, job: &Job, info: ExitInfo) -> Result<(), HostError> {
    let state = if info.code == 0 {
        JobState::Done
    } else {
        JobState::Failed
    };
    end(
        host,
        job,
        End {
            state,
            code: Some(info.code),
            cause: None,
            stop_note: None,
            ended_ms: info.ended_ms,
            error: None,
        },
    )
    .await
}

async fn lost(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    end(
        host,
        job,
        End {
            state: JobState::Lost,
            code: None,
            cause: None,
            stop_note: None,
            ended_ms: None,
            error: None,
        },
    )
    .await
}

async fn resume_launch(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let Some(spec) = &job.launch else {
        return Ok(());
    };
    if job.timed_out(host.now_ms()) {
        request_stop_if(host, &job.id, "timeout", |row| row.can_launch(true)).await?;
        return Ok(());
    }
    let mut job = job.clone();
    match launch(host, &mut job, spec, true).await {
        Ok(Launch::Completed(_, completion)) => ended(host, &job, completion.info).await,
        Ok(Launch::Running(_) | Launch::Unconfirmed) => reschedule(host, &job).await,
        Ok(Launch::Cancelled) => Ok(()),
        Ok(Launch::TimedOut) => {
            request_stop_if(host, &job.id, "timeout", |row| row.can_launch(true)).await?;
            Ok(())
        }
        Err(error) => {
            if launch_failed(host, &job, &error, true).await? {
                schedule(host, &job.id, 0).await;
            }
            Ok(())
        }
    }
}

async fn poll_boxed(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if !job.state.active() {
        return maybe_wake_stream(host, &job.id).await;
    }
    if let Some(record) = read_terminal(host, &job.id).await? {
        return settle_stream_terminal(host, &job.id, &record).await;
    }
    if let Some(terminal) = host.boxed_runs().terminal(&job.session_id, &job.id) {
        let snapshot = host
            .boxed_runs()
            .tail_snapshot(&job.session_id, &job.id, RESULT_TAIL);
        let record = build_persisted_terminal(snapshot, terminal);
        return settle_stream_terminal(host, &job.id, &record).await;
    }
    if host.boxed_runs().is_active(&job.session_id, &job.id) {
        if job.state == JobState::Stopping {
            host.boxed_runs().revoke(&job.session_id, &job.id);
        }
        return Ok(());
    }
    if job.state.in_flight() && !has_background_key(host, &job.id).await? {
        let _ = begin_boxed_background(host, &job.id).await?;
    }
    let terminal = if job.dir.is_some() {
        StreamTerminal::Disconnected
    } else {
        StreamTerminal::LaunchFailed(HostError::new(
            "not_submitted",
            "the command was not submitted to the sandbox",
        ))
    };
    let record = PersistedTerminal {
        terminal,
        tail: None,
    };
    settle_stream_terminal(host, &job.id, &record).await
}

async fn poll_running(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if !job.wake_on_completion {
        return Ok(());
    }
    let Some(dir) = &job.dir else {
        if job.launch.is_some() {
            return resume_launch(host, job).await;
        }
        return end(
            host,
            job,
            End {
                state: JobState::Failed,
                code: None,
                cause: Some("not_submitted"),
                stop_note: None,
                ended_ms: None,
                error: None,
            },
        )
        .await;
    };
    let Some(place) = job.place() else {
        return lost(host, job).await;
    };
    let began_ms = host.now_ms();
    let mut process = shell::probe(host, place, dir, false).await?;
    if matches!(process, Process::Gone | Process::Unverified) {
        host.sleep(GONE_RECHECK_MS).await;
        process = shell::probe(host, place, dir, false).await?;
    }
    match process {
        Process::Exited(info) => return ended(host, job, info).await,
        Process::Gone | Process::Unverified => return lost(host, job).await,
        Process::Pending if job.launch_expired(began_ms) => return lost(host, job).await,
        _ => {}
    }
    if job.timed_out(host.now_ms()) {
        request_stop(host, &job.id, false, "timeout").await?;
        return Ok(());
    }
    if job.state == JobState::Launching && matches!(process, Process::Alive) {
        update(host, &job.id, |row| {
            (row.state == JobState::Launching).then(|| row.state = JobState::Running)
        })
        .await?;
    }
    reschedule(host, job).await
}

async fn poll_stopping(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let (lost, stop_note) = if let Some(dir) = &job.dir {
        let Some(place) = job.place() else {
            return settle_stopping(host, job, true, None).await;
        };
        let began_ms = host.now_ms();
        match shell::probe(host, place, dir, true).await? {
            Process::Gone | Process::Exited(_) => (false, None),
            Process::Unverified => (false, Some(StopNote::GroupUnverified)),
            Process::Pending if job.launch_expired(began_ms) => (true, None),
            Process::Alive | Process::Pending => {
                schedule(host, &job.id, POLL_LOCAL_MS).await;
                return Ok(());
            }
        }
    } else {
        (false, None)
    };
    settle_stopping(host, job, lost, stop_note).await
}

async fn settle_stopping(
    host: &dyn Host,
    job: &Job,
    lost: bool,
    stop_note: Option<StopNote>,
) -> Result<(), HostError> {
    let state = if lost {
        JobState::Lost
    } else if job.cause.as_deref() == Some("cancelled") {
        JobState::Cancelled
    } else {
        JobState::Failed
    };
    let outcome = End {
        state,
        code: None,
        cause: job.cause.as_deref(),
        stop_note,
        ended_ms: None,
        error: None,
    };
    match finish_if(host, &job.id, outcome, |row| {
        row.state == JobState::Stopping && row.cause == job.cause
    })
    .await?
    {
        Some(row) => settle_terminal(host, &row).await,
        _ => Ok(()),
    }
}

pub(crate) async fn poll(host: &dyn Host, id: &str) -> Result<(), HostError> {
    let Some(job) = get_job(host, id).await? else {
        return Ok(());
    };
    if job.kind == JobKind::BoxedScript {
        return poll_boxed(host, &job).await;
    }
    match job.state {
        JobState::Launching | JobState::Running => poll_running(host, &job).await,
        JobState::Stopping => poll_stopping(host, &job).await,
        _ => settle_terminal(host, &job).await,
    }
}

pub(crate) async fn reconcile(host: &dyn Host) -> Result<(), HostError> {
    for job in list_jobs(host).await? {
        if job.kind == JobKind::BoxedScript {
            schedule(host, &job.id, 0).await;
            continue;
        }
        if job.state.in_flight() {
            let _ = begin_background(host, &job.id).await;
            if update(host, &job.id, |row| row.launch.take().map(|_| ()))
                .await
                .is_err()
            {
                continue;
            }
        }
        schedule(host, &job.id, 0).await;
    }
    Ok(())
}
