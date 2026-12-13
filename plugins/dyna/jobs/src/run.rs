use std::future::Future;

use dyna_session_contracts::{
    InterruptPendingReq, InterruptPendingRes, METHOD_INTERRUPT_PENDING, SESSION_INBOX,
};
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::Value;

use crate::boxed_tools::{RunHandle, StreamTerminal, TerminalOutcome};
use crate::host::{Host, HostError, call_json, decode};
use crate::manage::request_stop;
use crate::manifest::{FOREGROUND_MS, MAX_RUNNING, RESULT_TAIL, SLICE_SECS, TIMEOUT_CAP_MS};
use crate::poll::{capped, poll_interval, schedule};
use crate::shell::{self, Completion, Place, Slice, Start};
use crate::state::JobsState;
use crate::store::{
    End, Job, JobKind, JobState, LaunchSpec, begin_background, begin_boxed_background, finish,
    finish_if, get_job, has_terminal, insert_job, prune_finished, put_job, session_jobs, update,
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
    pub(crate) args: RunArgs,
    pub(crate) script: Option<String>,
    pub(crate) kind: JobKind,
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
        backend_used: None,
        run_id: None,
        images: Vec::new(),
        exit_code,
    }
}

async fn check_capacity(host: &dyn Host, session_id: &str) -> Result<(), HostError> {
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
    Ok(())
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
            args,
            script: None,
            kind: JobKind::Workspace,
        },
    )
    .await
}

pub(crate) async fn run_job(
    state: &JobsState,
    host: &dyn Host,
    spec: RunSpec<'_>,
) -> Result<InvokeToolRes, HostError> {
    let session_id = spec.session_id;
    let args = spec.args;
    let boxed_transport = if spec.kind == JobKind::BoxedScript {
        Some(crate::boxed_tools::require_transport(host)?)
    } else {
        None
    };
    check_capacity(host, session_id).await?;
    let started_ms = host.now_ms();
    let launch_spec = LaunchSpec {
        cwd: args.cwd.clone(),
        script: spec.script,
        boxed_tool_exclusions: if boxed_transport.is_some() {
            Some(crate::boxed_tools::tool_exclusions(host, session_id).await?)
        } else {
            None
        },
    };
    let mut job = new_job(state, session_id, started_ms, (args, spec.kind), &launch_spec);
    insert_job(host, &job).await?;
    if let Some(transport) = boxed_transport {
        let handle = crate::boxed_tools::spawn_run(host, transport, &job, launch_spec);
        let mut response = wait_foreground_stream(host, &job, &handle).await?;
        response.backend_used = Some("sandbox".to_owned());
        response.run_id = Some(job.id.clone());
        return Ok(response);
    }
    let id = job.id.clone();
    let target = WaitTarget {
        id: &id,
        session_id,
        started_ms: job.started_ms,
    };
    let deadline = foreground_deadline(&job);
    let work = launch(host, &mut job, &launch_spec, false);
    let mut response = match wait_work(host, target, deadline, work).await {
        Ok(Ok(Launch::Running(dir))) => wait_foreground(host, &job, &dir).await?,
        Ok(Ok(Launch::Completed(dir, completion))) => exited(host, &job, &dir, completion).await?,
        Ok(Ok(Launch::Unconfirmed)) => background(host, &job, None).await?,
        Ok(Ok(Launch::Cancelled)) => return Ok(cancelled_result()),
        Ok(Ok(Launch::TimedOut)) => return timed_out(host, &job).await,
        Ok(Err(error)) => return fail_launch(host, &job, error).await,
        Err(reason) => return step_aside(host, &job, reason).await,
    };
    if job.dir.is_some() && job.sandbox_service.is_some() {
        response.backend_used = Some("sandbox".to_owned());
    }
    if job.kind == JobKind::BoxedScript {
        response.run_id = Some(job.id.clone());
    }
    Ok(response)
}

fn new_job(
    state: &JobsState,
    session_id: &str,
    started_ms: i64,
    (args, kind): (RunArgs, JobKind),
    launch_spec: &LaunchSpec,
) -> Job {
    Job {
        id: state.next_id(started_ms),
        session_id: session_id.to_owned(),
        command: args.command,
        description: args.description.unwrap_or_default(),
        started_ms,
        state: JobState::Launching,
        exit_code: None,
        dir: None,
        wake_on_completion: false,
        woken: false,
        timeout_ms: args.timeout_ms.map(|ms| ms.clamp(1, TIMEOUT_CAP_MS)),
        cause: None,
        stop_note: None,
        ended_ms: None,
        read_offset: 0,
        polls: 0,
        sandbox_service: None,
        sandbox_generation: None,
        launch: Some(launch_spec.clone()),
        error: None,
        launch_ms: None,
        kind,
        stream_tail: None,
    }
}

pub(crate) enum Launch {
    Running(String),
    Completed(String, Completion),
    Unconfirmed,
    Cancelled,
    TimedOut,
}

pub(crate) async fn launch(
    host: &dyn Host,
    job: &mut Job,
    spec: &LaunchSpec,
    resumed: bool,
) -> Result<Launch, HostError> {
    prune_finished(host, &job.session_id)
        .await
        .inspect_err(|_| {
            host.pending_ensures().remove(&job.id);
        })?;
    if !prepare_sandbox(host, job, resumed).await? {
        return Ok(Launch::TimedOut);
    }
    let service = job.sandbox_service.as_deref().ok_or_else(|| {
        HostError::new(
            "compute_unavailable",
            "no compute service was prepared for this job",
        )
    })?;
    let place = Place {
        service,
        session_id: &job.session_id,
        cwd: spec.cwd.as_deref(),
    };
    let dir = format!("/tmp/dyna-jobs/{}", job.id);
    let (claimed_ms, stored) = match claim_launch(host, job, &dir, resumed).await? {
        Claim::Won { claimed_ms, stored } => (claimed_ms, stored),
        Claim::TimedOut => return Ok(Launch::TimedOut),
        Claim::Lost => return Ok(Launch::Cancelled),
    };
    job.dir = Some(dir.clone());
    job.launch_ms = Some(claimed_ms);
    stored?;
    let script = spec.script.as_deref().unwrap_or(&job.command);
    submit_launch(host, job, place, dir, script).await
}

async fn submit_launch(
    host: &dyn Host,
    job: &Job,
    place: Place<'_>,
    dir: String,
    script: &str,
) -> Result<Launch, HostError> {
    let timing = shell::StartTiming {
        expiry_ms: job.launch_expiry_ms(),
        foreground_ms: (!job.wake_on_completion)
            .then(|| u64::try_from(foreground_deadline(job) - host.now_ms()).unwrap_or(0)),
    };
    match shell::start(host, place, &dir, script, timing).await? {
        Start::Unconfirmed => return Ok(Launch::Unconfirmed),
        Start::Acknowledged(Some(completion)) => return Ok(Launch::Completed(dir, completion)),
        Start::Acknowledged(None) => {}
    }
    Ok(update(host, &job.id, |row| {
        (row.state == JobState::Launching && row.wake_on_completion == job.wake_on_completion)
            .then(|| row.state = JobState::Running)
    })
    .await?
    .map_or(Launch::Cancelled, |()| Launch::Running(dir)))
}

fn admission_unknown() -> HostError {
    HostError::new(
        "compute_admission_unknown",
        "compute admission was interrupted before confirmation; retry the command",
    )
}

async fn prepare_sandbox(
    host: &dyn Host,
    job: &mut Job,
    resumed: bool,
) -> Result<bool, HostError> {
    let Some(mut rx) = host.pending_ensures().get(&job.id) else {
        return Err(admission_unknown());
    };
    let ready = crate::sandbox::wait_ensure(&mut rx);
    let ensured = if let (true, Some(limit)) = (resumed, job.timeout_ms) {
        let left = limit - (host.now_ms() - job.started_ms);
        let wait = std::time::Duration::from_millis(u64::try_from(left).unwrap_or(0));
        match tokio::time::timeout(wait, ready).await {
            Ok(Ok(ensured)) => ensured,
            Ok(Err(err)) => {
                host.pending_ensures().remove(&job.id);
                return Err(err);
            }
            Err(_) => {
                host.pending_ensures().remove(&job.id);
                return Ok(false);
            }
        }
    } else {
        match ready.await {
            Ok(ensured) => ensured,
            Err(err) => {
                host.pending_ensures().remove(&job.id);
                return Err(err);
            }
        }
    };
    job.sandbox_service = Some(ensured.service);
    job.sandbox_generation = ensured.generation;
    Ok(true)
}

enum Claim {
    Won {
        claimed_ms: i64,
        stored: Result<(), HostError>,
    },
    Lost,
    TimedOut,
}

async fn claim_launch(
    host: &dyn Host,
    job: &Job,
    dir: &str,
    resumed: bool,
) -> Result<Claim, HostError> {
    let _hold = host.gate().hold().await;
    let row = get_job(host, &job.id).await;
    if matches!(&row, Ok(Some(row)) if row.can_launch(!resumed)) {
        return Ok(Claim::Lost);
    }
    let admitted = host.pending_ensures().remove(&job.id);
    let Some(mut row) = row? else {
        return Ok(Claim::Lost);
    };
    if !row.can_launch(resumed) {
        return Ok(Claim::Lost);
    }
    let claimed_ms = host.now_ms();
    if resumed && row.timed_out(claimed_ms) {
        return Ok(Claim::TimedOut);
    }
    if !admitted {
        return Err(admission_unknown());
    }
    row.dir = Some(dir.to_owned());
    row.launch = None;
    row.launch_ms = Some(claimed_ms);
    row.sandbox_service.clone_from(&job.sandbox_service);
    row.sandbox_generation.clone_from(&job.sandbox_generation);
    Ok(Claim::Won {
        claimed_ms,
        stored: put_job(host, &row).await,
    })
}

async fn fail_launch(
    host: &dyn Host,
    job: &Job,
    error: HostError,
) -> Result<InvokeToolRes, HostError> {
    if launch_failed(host, job, &error, false).await? {
        Err(error)
    } else {
        Ok(cancelled_result())
    }
}

pub(crate) async fn launch_failed(
    host: &dyn Host,
    job: &Job,
    error: &HostError,
    resumed: bool,
) -> Result<bool, HostError> {
    let claimed = job.dir.is_some();
    let not_dispatched = error.code == shell::SANDBOX_EXEC_NOT_DISPATCHED;
    if claimed && !not_dispatched {
        if resumed {
            let _ = update(host, &job.id, |row| {
                row.state
                    .in_flight()
                    .then(|| row.error = Some(error.message.clone()))
            })
            .await?;
        }
        return request_stop(host, &job.id, !resumed, "launch").await;
    }
    Ok(finish_if(
        host,
        &job.id,
        End {
            state: JobState::Failed,
            code: None,
            cause: Some("launch"),
            stop_note: None,
            ended_ms: None,
            error: resumed.then_some(error.message.as_str()),
        },
        |row| {
            if claimed {
                row.state.in_flight() && row.wake_on_completion == resumed
            } else {
                row.can_launch(resumed)
            }
        },
    )
    .await?
    .is_some())
}

async fn interrupted(host: &dyn Host, session_id: &str, since_ms: Option<i64>) -> Option<String> {
    let req = InterruptPendingReq {
        session_id: session_id.to_owned(),
        since_ms,
    };
    let res: InterruptPendingRes = call_json(host, SESSION_INBOX, METHOD_INTERRUPT_PENDING, &req)
        .await
        .ok()?;
    if res.pending { res.reason } else { None }
}

fn foreground_deadline(job: &Job) -> i64 {
    job.started_ms + job.timeout_ms.unwrap_or(FOREGROUND_MS).min(FOREGROUND_MS)
}

enum WaitEnd {
    Deadline,
    Message(String),
    Stopped,
}

#[derive(Clone, Copy)]
struct WaitTarget<'a> {
    id: &'a str,
    session_id: &'a str,
    started_ms: i64,
}

async fn wait_work<T>(
    host: &dyn Host,
    target: WaitTarget<'_>,
    deadline: i64,
    work: impl Future<Output = T>,
) -> Result<T, WaitEnd> {
    use std::time::Duration;

    let WaitTarget {
        id,
        session_id,
        started_ms,
    } = target;
    let remaining = u64::try_from(deadline - host.now_ms()).unwrap_or(0);
    if remaining == 0 {
        return Err(WaitEnd::Deadline);
    }
    let watch = async {
        loop {
            if matches!(get_job(host, id).await, Ok(row) if !row.as_ref().is_some_and(|job| job.state.in_flight()))
            {
                return WaitEnd::Stopped;
            }
            if let Some(reason) = interrupted(host, session_id, Some(started_ms)).await {
                return WaitEnd::Message(reason);
            }
            tokio::time::sleep(Duration::from_secs(SLICE_SECS)).await;
        }
    };
    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_millis(remaining)) => Err(WaitEnd::Deadline),
        reason = watch => Err(reason),
        value = work => Ok(value),
    }
}

async fn step_aside(
    host: &dyn Host,
    job: &Job,
    reason: WaitEnd,
) -> Result<InvokeToolRes, HostError> {
    match reason {
        WaitEnd::Stopped => {
            host.pending_ensures().remove(&job.id);
            Ok(cancelled_result())
        }
        WaitEnd::Message(sender) => background(host, job, Some(&sender)).await,
        WaitEnd::Deadline if job.timeout_ms.is_some_and(|ms| ms <= FOREGROUND_MS) => {
            timed_out(host, job).await
        }
        WaitEnd::Deadline => background(host, job, None).await,
    }
}

struct InlineImageGuard<'a> {
    handle: &'a RunHandle,
    armed: bool,
}

impl<'a> InlineImageGuard<'a> {
    fn new(handle: &'a RunHandle) -> Self {
        Self {
            handle,
            armed: true,
        }
    }

    fn take(mut self) -> Vec<nacho_contracts::llm::ImageAttachment> {
        self.armed = false;
        self.handle.take_inline_images()
    }

    fn discard(mut self) -> usize {
        self.armed = false;
        self.handle.discard_images()
    }
}

impl Drop for InlineImageGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.handle.discard_images();
        }
    }
}

async fn wait_foreground_stream(
    host: &dyn Host,
    job: &Job,
    handle: &RunHandle,
) -> Result<InvokeToolRes, HostError> {
    let image_guard = InlineImageGuard::new(handle);
    let deadline = foreground_deadline(job);
    let target = WaitTarget {
        id: &job.id,
        session_id: &job.session_id,
        started_ms: job.started_ms,
    };
    match wait_work(host, target, deadline, handle.wait_outcome()).await {
        Ok(outcome) => outcome_to_response(job, &outcome, handle, image_guard),
        Err(reason) => {
            if let Some(outcome) = handle.outcome() {
                return outcome_to_response(job, &outcome, handle, image_guard);
            }
            step_aside_stream(host, job, handle, reason, image_guard).await
        }
    }
}

async fn step_aside_stream(
    host: &dyn Host,
    job: &Job,
    handle: &RunHandle,
    reason: WaitEnd,
    image_guard: InlineImageGuard<'_>,
) -> Result<InvokeToolRes, HostError> {
    match reason {
        WaitEnd::Stopped => {
            match tokio::time::timeout(
                std::time::Duration::from_millis(2_500),
                handle.wait_outcome(),
            )
            .await
            {
                Ok(outcome) => outcome_to_response(job, &outcome, handle, image_guard),
                Err(_) => {
                    image_guard.discard();
                    Ok(result(
                        false,
                        "Stop requested".to_owned(),
                        "Stop requested; waiting for the sandbox to confirm exit.".to_owned(),
                        None,
                    ))
                }
            }
        }
        WaitEnd::Deadline if job.timeout_ms.is_some_and(|ms| ms <= FOREGROUND_MS) => {
            let _ = request_stop(host, &job.id, true, "timeout").await?;
            let lasted = format_duration(host.now_ms() - job.started_ms);
            match tokio::time::timeout(
                std::time::Duration::from_millis(2_500),
                handle.wait_outcome(),
            )
            .await
            {
                Ok(TerminalOutcome::Persisted(StreamTerminal::Cancelled)) => {
                    image_guard.discard();
                    let summary = format!("Command stopped by its timeout after {lasted}");
                    Ok(result(false, summary.clone(), summary, None))
                }
                Ok(outcome) => outcome_to_response(job, &outcome, handle, image_guard),
                Err(_) => {
                    image_guard.discard();
                    let summary = format!(
                        "Timeout stop requested after {lasted}; waiting for the sandbox to confirm exit."
                    );
                    Ok(result(false, summary.clone(), summary, None))
                }
            }
        }
        WaitEnd::Message(sender) => {
            background_stream(host, job, handle, Some(&sender), image_guard).await
        }
        WaitEnd::Deadline => background_stream(host, job, handle, None, image_guard).await,
    }
}

async fn background_stream(
    host: &dyn Host,
    job: &Job,
    handle: &RunHandle,
    sender: Option<&str>,
    image_guard: InlineImageGuard<'_>,
) -> Result<InvokeToolRes, HostError> {
    let Some(state) = begin_boxed_background(host, &job.id).await? else {
        let outcome = match handle.outcome() {
            Some(outcome) => outcome,
            None => handle.wait_outcome().await,
        };
        return outcome_to_response(job, &outcome, handle, image_guard);
    };
    let discarded_images = image_guard.discard();
    let ready = match handle.outcome() {
        Some(_) => Ok(true),
        None => has_terminal(host, &job.id).await,
    };
    let woken = match ready {
        Ok(true) => crate::poll::maybe_wake_stream(host, &job.id).await,
        Ok(false) => Ok(()),
        Err(err) => Err(err),
    };
    if woken.is_err() {
        schedule(host, &job.id, crate::manifest::POLL_LOCAL_MS).await;
    }
    Ok(background_response(job, state, sender, discarded_images))
}

fn outcome_to_response(
    job: &Job,
    outcome: &TerminalOutcome,
    handle: &RunHandle,
    image_guard: InlineImageGuard<'_>,
) -> Result<InvokeToolRes, HostError> {
    match outcome {
        TerminalOutcome::Persisted(terminal) => {
            terminal_to_response(job, terminal, handle, image_guard)
        }
        TerminalOutcome::PersistFailed { message, .. } => {
            image_guard.discard();
            Ok(result(
                false,
                "error [terminal_persist_failed]".to_owned(),
                message.clone(),
                None,
            ))
        }
    }
}

fn terminal_to_response(
    job: &Job,
    terminal: &StreamTerminal,
    handle: &RunHandle,
    image_guard: InlineImageGuard<'_>,
) -> Result<InvokeToolRes, HostError> {
    if let StreamTerminal::LaunchFailed(err) = terminal {
        image_guard.discard();
        return Err(err.clone());
    }
    let (raw, truncated) = handle.snapshot_output();
    let mut response = stream_result(job, terminal, &raw, truncated);
    response.backend_used = Some("sandbox".to_owned());
    response.run_id = Some(job.id.clone());
    if matches!(terminal, StreamTerminal::Exit { code: 0, .. }) {
        response.images = image_guard.take();
    } else {
        image_guard.discard();
    }
    Ok(response)
}

fn stream_result(
    job: &Job,
    terminal: &StreamTerminal,
    raw: &[u8],
    buffer_truncated: bool,
) -> InvokeToolRes {
    match terminal {
        StreamTerminal::Exit {
            code,
            output_truncated,
        } => {
            let summary = match job.description.trim() {
                "" => format!("Command exited with code {code}"),
                text => text.to_owned(),
            };
            result(
                *code == 0,
                summary,
                format_stream_output(raw, *output_truncated || buffer_truncated),
                Some(*code),
            )
        }
        StreamTerminal::Cancelled => cancelled_result(),
        StreamTerminal::Failed { message } => result(
            false,
            "error [boxed_stream_failed]".to_owned(),
            message.clone(),
            None,
        ),
        StreamTerminal::Disconnected => result(
            false,
            "Sandbox stream disconnected".to_owned(),
            "The sandbox stream disconnected before exit was confirmed; the remote script may still be running."
                .to_owned(),
            None,
        ),
        StreamTerminal::LaunchFailed(err) => {
            result(false, format!("error [{}]", err.code), err.message.clone(), None)
        }
    }
}

fn format_stream_output(raw: &[u8], remote_truncated: bool) -> String {
    let (shown, cut) = tail_lossy(raw, RESULT_TAIL);
    if cut || remote_truncated {
        format!("[output cut to the last 8 KiB; use job output to read pages]\n{shown}")
    } else {
        shown
    }
}

async fn wait_foreground(
    host: &dyn Host,
    job: &Job,
    dir: &str,
) -> Result<InvokeToolRes, HostError> {
    let Some(place) = job.place() else {
        return background(host, job, None).await;
    };
    let deadline = foreground_deadline(job);
    let target = WaitTarget {
        id: &job.id,
        session_id: &job.session_id,
        started_ms: job.started_ms,
    };
    let remaining = u64::try_from(deadline - host.now_ms()).unwrap_or(0);
    let seconds = remaining.div_ceil(1000).max(1);
    let work = shell::wait_slice(host, place, dir, seconds);
    match wait_work(host, target, deadline, work).await {
        Ok(Ok(Slice::Waiting)) => step_aside(host, job, WaitEnd::Deadline).await,
        Ok(Ok(Slice::Exited(completion))) => exited(host, job, dir, completion).await,
        Ok(Err(_)) => background(host, job, None).await,
        Err(reason) => step_aside(host, job, reason).await,
    }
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
    dir: &str,
    Completion { info, output }: Completion,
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
            stop_note: None,
            ended_ms: info.ended_ms,
            error: None,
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
    Ok(result(
        info.code == 0,
        summary,
        format_output(dir, &output),
        Some(info.code),
    ))
}

async fn timed_out(host: &dyn Host, job: &Job) -> Result<InvokeToolRes, HostError> {
    if !request_stop(host, &job.id, true, "timeout").await? {
        return Ok(cancelled_result());
    }
    let lasted = format_duration(host.now_ms() - job.started_ms);
    let summary = format!("Command stopped by its timeout after {lasted}");
    Ok(result(false, summary.clone(), summary, None))
}

async fn background(
    host: &dyn Host,
    job: &Job,
    sender: Option<&str>,
) -> Result<InvokeToolRes, HostError> {
    let moved = begin_background(host, &job.id).await;
    if !matches!(moved, Ok(None)) && job.kind != JobKind::BoxedScript {
        schedule(
            host,
            &job.id,
            capped(job, poll_interval(job), host.now_ms()),
        )
        .await;
    }
    let Some(state) = moved? else {
        return Ok(cancelled_result());
    };
    Ok(background_response(job, state, sender, 0))
}

fn background_response(
    job: &Job,
    state: JobState,
    sender: Option<&str>,
    discarded_images: usize,
) -> InvokeToolRes {
    let (summary, mut status) = if state == JobState::Launching {
        let prefix = sender.map_or_else(String::new, |who| format!("{who} sent you a message; "));
        (
            "Launching in the background",
            format!(
                "{prefix}launching in the background. Dyna will wake you when it finishes or if it could not start."
            ),
        )
    } else {
        let prefix = sender.map_or_else(String::new, |who| {
            format!("{who} sent you a message, so this command ")
        });
        (
            "Moved to the background",
            format!(
                "{prefix}moved to the background, where it keeps running. job output reads its new output, and Dyna will wake you when it completes."
            ),
        )
    };
    if discarded_images > 0 {
        let note = if discarded_images == 1 {
            " 1 inline image was discarded on background handoff.".to_owned()
        } else {
            format!(" {discarded_images} inline images were discarded on background handoff.")
        };
        status.push_str(&note);
    }
    let mut response = result(
        true,
        summary.to_owned(),
        format!("[job {}] {status}", job.id),
        None,
    );
    if job.kind == JobKind::BoxedScript {
        response.backend_used = Some("sandbox".to_owned());
        response.run_id = Some(job.id.clone());
    }
    response
}
