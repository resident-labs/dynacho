use std::sync::Arc;
use std::time::Duration;

use dyna_session_contracts::BoxedSubcallRecord;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::dispatch::{DispatchScope, dispatch_tool_request, spawn_subcall_sink};
use super::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, EXCLUDED_TOOLS, HostFrame, RunHandle,
    SandboxFrame, StreamTerminal, TerminalOutcome, ToolFrameError,
};
use crate::host::{Host, HostError};
use crate::manifest::{POLL_LOCAL_MS, RESULT_TAIL};
use crate::store::{
    Job, JobKind, JobState, LaunchSpec, PersistedTerminal, get_job, prune_finished, put_job, update,
};

const CANCEL_GRACE: Duration = Duration::from_secs(2);
const PERSIST_RETRY_ATTEMPTS: usize = 3;
const PERSIST_RETRY_DELAY: Duration = Duration::from_millis(25);

pub(super) struct OwnerArgs {
    pub(super) host: Arc<dyn Host>,
    pub(super) transport: Arc<dyn BoxedStreamTransport>,
    pub(super) handle: Arc<RunHandle>,
    pub(super) job: Job,
    pub(super) spec: LaunchSpec,
    pub(super) ttl_ms: i64,
}

pub(super) async fn run_owner(mut args: OwnerArgs) {
    let deadline =
        Instant::now() + Duration::from_millis(u64::try_from(args.ttl_ms).unwrap_or(u64::MAX));
    let mut cancel_rx = args.handle.subscribe_cancel();
    let terminal = run_lifecycle(&mut args, &mut cancel_rx, deadline).await;
    let record = crate::poll::build_persisted_terminal(
        Some(args.handle.tail_snapshot(RESULT_TAIL)),
        terminal.clone(),
    );
    match persist_terminal_with_retry(args.host.as_ref(), &args.job.id, &record).await {
        Ok(winning) => {
            if crate::poll::project_stream_terminal(args.host.as_ref(), &args.job.id, &winning)
                .await
                .is_err()
            {
                crate::poll::schedule(args.host.as_ref(), &args.job.id, POLL_LOCAL_MS).await;
            }
            args.handle
                .finish(TerminalOutcome::Persisted(winning.terminal));
        }
        Err(err) => {
            crate::poll::schedule(args.host.as_ref(), &args.job.id, POLL_LOCAL_MS).await;
            args.handle.finish(TerminalOutcome::PersistFailed {
                observed: terminal,
                message: format!(
                    "failed to persist terminal outcome for job {}: {}",
                    args.job.id, err.message
                ),
            });
        }
    }
}

async fn persist_terminal_with_retry(
    host: &dyn Host,
    id: &str,
    record: &PersistedTerminal,
) -> Result<PersistedTerminal, HostError> {
    let mut last_err = None;
    for attempt in 0..PERSIST_RETRY_ATTEMPTS {
        match crate::poll::persist_stream_terminal(host, id, record).await {
            Ok(winning) => return Ok(winning),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < PERSIST_RETRY_ATTEMPTS {
                    tokio::time::sleep(PERSIST_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| HostError::new("storage", "failed to persist terminal")))
}

async fn run_lifecycle(
    args: &mut OwnerArgs,
    cancel_rx: &mut watch::Receiver<bool>,
    deadline: Instant,
) -> StreamTerminal {
    let exclusions = match boxed_exclusions(&args.spec) {
        Ok(list) => list,
        Err(err) => return StreamTerminal::LaunchFailed(err),
    };
    if *cancel_rx.borrow() {
        return StreamTerminal::Cancelled;
    }
    let host = args.host.as_ref();
    let _ = prune_finished(host, &args.job.session_id).await;
    let ensured = tokio::select! {
        biased;
        () = wait_cancelled(cancel_rx) => return StreamTerminal::Cancelled,
        () = tokio::time::sleep_until(deadline) => {
            let _ = crate::manage::request_stop(host, &args.job.id, false, "timeout").await;
            return StreamTerminal::Cancelled;
        }
        res = crate::sandbox::ensure(host, &args.job.session_id, true) => res,
    };
    let ensured = match ensured {
        Ok(ensured) => ensured,
        Err(err) => return StreamTerminal::LaunchFailed(err),
    };
    args.job.sandbox_service = Some(ensured.service.clone());
    args.job.sandbox_generation = ensured.generation.clone();
    let dir = format!("/tmp/dyna-jobs/{}", args.job.id);
    match claim_stream_launch(host, &args.job, &dir).await {
        Ok(true) => args.job.dir = Some(dir),
        Ok(false) => return StreamTerminal::Cancelled,
        Err(err) => return StreamTerminal::LaunchFailed(err),
    }
    let script = args
        .spec
        .script
        .as_deref()
        .unwrap_or(&args.job.command)
        .to_owned();
    let open = BoxedStreamOpen {
        session_id: args.job.session_id.clone(),
        run_id: args.job.id.clone(),
        service: ensured.service,
        generation: ensured.generation,
        cwd: args.spec.cwd.clone(),
        script,
        ttl_ms: args.ttl_ms,
    };
    let subcalls = spawn_subcall_sink(host.clone_host(), args.job.session_id.clone());
    let ctx = PumpContext {
        session_id: &args.job.session_id,
        run_id: &args.job.id,
        exclusions: &exclusions,
        subcalls: &subcalls,
        handle: &args.handle,
        deadline,
    };
    open_and_pump(host, args.transport.as_ref(), open, &ctx, cancel_rx).await
}

fn boxed_exclusions(spec: &LaunchSpec) -> Result<Vec<String>, HostError> {
    let extra = spec.boxed_exclusions(JobKind::BoxedScript)?;
    Ok(EXCLUDED_TOOLS
        .into_iter()
        .map(str::to_owned)
        .chain(extra.into_iter().flatten().cloned())
        .collect())
}

async fn claim_stream_launch(host: &dyn Host, job: &Job, dir: &str) -> Result<bool, HostError> {
    let _hold = host.gate().hold().await;
    let Some(mut row) = get_job(host, &job.id).await? else {
        return Ok(false);
    };
    if row.state != JobState::Launching || row.dir.is_some() || row.launch.is_none() {
        return Ok(false);
    }
    let claimed_ms = host.now_ms();
    if row.timed_out(claimed_ms) {
        return Ok(false);
    }
    row.dir = Some(dir.to_owned());
    row.launch = None;
    row.launch_ms = Some(claimed_ms);
    row.sandbox_service.clone_from(&job.sandbox_service);
    row.sandbox_generation.clone_from(&job.sandbox_generation);
    put_job(host, &row).await?;
    Ok(true)
}

struct PumpContext<'a> {
    session_id: &'a str,
    run_id: &'a str,
    exclusions: &'a [String],
    subcalls: &'a mpsc::Sender<BoxedSubcallRecord>,
    handle: &'a RunHandle,
    deadline: Instant,
}

async fn open_and_pump(
    host: &dyn Host,
    transport: &dyn BoxedStreamTransport,
    open: BoxedStreamOpen,
    ctx: &PumpContext<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> StreamTerminal {
    if *cancel_rx.borrow() {
        return StreamTerminal::Cancelled;
    }
    let opened = tokio::select! {
        biased;
        () = wait_cancelled(cancel_rx) => return StreamTerminal::Disconnected,
        () = tokio::time::sleep_until(ctx.deadline) => {
            let _ = crate::manage::request_stop(host, ctx.run_id, false, "timeout").await;
            return StreamTerminal::Disconnected;
        }
        res = transport.open_stream(open) => res,
    };
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(err) => return StreamTerminal::Failed { message: err.message },
    };
    let _ = update(host, ctx.run_id, |row| {
        (row.state == JobState::Launching).then(|| row.state = JobState::Running)
    })
    .await;
    let terminal = pump_stream(host, &mut *stream, ctx, cancel_rx).await;
    let _ = tokio::time::timeout(CANCEL_GRACE, stream.close()).await;
    terminal
}

async fn pump_stream(
    host: &dyn Host,
    stream: &mut dyn BoxedStream,
    ctx: &PumpContext<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> StreamTerminal {
    loop {
        if *cancel_rx.borrow() {
            return drain_after_cancel(stream, ctx).await;
        }
        let next = tokio::select! {
            biased;
            () = wait_cancelled(cancel_rx) => return drain_after_cancel(stream, ctx).await,
            () = tokio::time::sleep_until(ctx.deadline) => {
                let _ = crate::manage::request_stop(host, ctx.run_id, false, "timeout").await;
                return drain_after_cancel(stream, ctx).await;
            }
            frame = stream.next_frame() => frame,
        };
        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) | Err(_) => return StreamTerminal::Disconnected,
        };
        if let Some(terminal) = handle_frame(host, stream, ctx, cancel_rx, frame).await {
            return terminal;
        }
    }
}

async fn handle_frame(
    host: &dyn Host,
    stream: &mut dyn BoxedStream,
    ctx: &PumpContext<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
    frame: SandboxFrame,
) -> Option<StreamTerminal> {
    match frame {
        SandboxFrame::Stdout { chunk } | SandboxFrame::Stderr { chunk } => {
            ctx.handle.append_output(chunk.as_bytes());
            None
        }
        SandboxFrame::ToolReq { id, method, params } => {
            handle_tool_req(host, stream, ctx, cancel_rx, (id, method, params)).await
        }
        SandboxFrame::Exit {
            code,
            output_truncated,
        } => {
            if output_truncated {
                ctx.handle.mark_truncated();
            }
            Some(StreamTerminal::Exit {
                code,
                output_truncated,
            })
        }
        SandboxFrame::Cancelled => Some(StreamTerminal::Cancelled),
        SandboxFrame::Failed { message } => Some(StreamTerminal::Failed { message }),
    }
}

async fn run_bounded<T>(
    host: &dyn Host,
    run_id: &str,
    deadline: Instant,
    cancel_rx: &mut watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = wait_cancelled(cancel_rx) => None,
        () = tokio::time::sleep_until(deadline) => {
            let _ = crate::manage::request_stop(host, run_id, false, "timeout").await;
            None
        }
        res = work => Some(res),
    }
}

async fn handle_tool_req(
    host: &dyn Host,
    stream: &mut dyn BoxedStream,
    ctx: &PumpContext<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
    (id, method, params): (String, String, Value),
) -> Option<StreamTerminal> {
    if *cancel_rx.borrow() {
        return Some(drain_after_cancel(stream, ctx).await);
    }
    let scope = DispatchScope {
        session_id: ctx.session_id,
        run_id: ctx.run_id,
        exclusions: ctx.exclusions,
        subcalls: ctx.subcalls,
    };
    let Some(dispatched) = run_bounded(
        host,
        ctx.run_id,
        ctx.deadline,
        cancel_rx,
        dispatch_tool_request(host, &scope, &method, params),
    )
    .await
    else {
        return Some(drain_after_cancel(stream, ctx).await);
    };
    if *cancel_rx.borrow() {
        return Some(drain_after_cancel(stream, ctx).await);
    }
    let reply = tool_res_frame(id, dispatched);
    let Some(sent) =
        run_bounded(host, ctx.run_id, ctx.deadline, cancel_rx, stream.send_frame(reply)).await
    else {
        return Some(drain_after_cancel(stream, ctx).await);
    };
    sent.is_err().then_some(StreamTerminal::Disconnected)
}

async fn drain_after_cancel(stream: &mut dyn BoxedStream, ctx: &PumpContext<'_>) -> StreamTerminal {
    let grace = (Instant::now() + CANCEL_GRACE).min(ctx.deadline + CANCEL_GRACE);
    let sent = tokio::time::timeout_at(grace, stream.send_frame(HostFrame::Cancel)).await;
    if !matches!(sent, Ok(Ok(()))) {
        return StreamTerminal::Disconnected;
    }
    loop {
        let next = tokio::select! {
            biased;
            () = tokio::time::sleep_until(grace) => return StreamTerminal::Disconnected,
            frame = stream.next_frame() => frame,
        };
        match next {
            Ok(Some(SandboxFrame::Stdout { chunk })) | Ok(Some(SandboxFrame::Stderr { chunk })) => {
                ctx.handle.append_output(chunk.as_bytes());
            }
            Ok(Some(SandboxFrame::Cancelled)) => return StreamTerminal::Cancelled,
            Ok(Some(SandboxFrame::Exit {
                code,
                output_truncated,
            })) => {
                if output_truncated {
                    ctx.handle.mark_truncated();
                }
                return StreamTerminal::Exit {
                    code,
                    output_truncated,
                };
            }
            Ok(Some(SandboxFrame::Failed { message })) => {
                return StreamTerminal::Failed { message };
            }
            Ok(Some(SandboxFrame::ToolReq { .. })) => {}
            Ok(None) | Err(_) => return StreamTerminal::Disconnected,
        }
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn tool_res_frame(id: String, res: Result<Value, HostError>) -> HostFrame {
    match res {
        Ok(result) => HostFrame::ToolRes {
            id,
            result: Some(result),
            error: None,
        },
        Err(err) => HostFrame::ToolRes {
            id,
            result: None,
            error: Some(ToolFrameError {
                code: err.code,
                message: err.message,
            }),
        },
    }
}
