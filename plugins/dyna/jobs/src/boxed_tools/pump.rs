use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use super::dispatch::{DispatchScope, dispatch_tool_request};
use super::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, EXCLUDED_TOOLS, HostFrame, RunHandle,
    SandboxFrame, StreamTerminal, ToolFrameError,
};
use crate::host::{Host, HostError};
use crate::manifest::{POLL_LOCAL_MS, RESULT_TAIL};
use crate::store::{
    Job, JobKind, JobState, LaunchSpec, PersistedTerminal, StreamTail, get_job, prune_finished,
    put_job, update,
};

const CANCEL_GRACE: Duration = Duration::from_secs(2);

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
    let terminal = run_lifecycle(
        args.host.as_ref(),
        args.transport.as_ref(),
        &args.handle,
        &mut args.job,
        &args.spec,
        &mut cancel_rx,
        deadline,
        args.ttl_ms,
    )
    .await;
    let record = build_persisted_terminal(&args.handle, terminal.clone());
    if crate::poll::settle_stream_terminal(args.host.as_ref(), &args.job.id, &record)
        .await
        .is_err()
    {
        crate::poll::schedule(args.host.as_ref(), &args.job.id, POLL_LOCAL_MS).await;
    }
    args.handle.finish(terminal);
}

fn build_persisted_terminal(handle: &RunHandle, terminal: StreamTerminal) -> PersistedTerminal {
    let remote_truncated = matches!(
        terminal,
        StreamTerminal::Exit {
            output_truncated: true,
            ..
        }
    );
    let (raw, abs_start, cut) = handle.tail_snapshot(RESULT_TAIL);
    let tail = (!raw.is_empty() || remote_truncated).then(|| {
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

#[allow(clippy::too_many_arguments)]
async fn run_lifecycle(
    host: &dyn Host,
    transport: &dyn BoxedStreamTransport,
    handle: &RunHandle,
    job: &mut Job,
    spec: &LaunchSpec,
    cancel_rx: &mut watch::Receiver<bool>,
    deadline: Instant,
    ttl_ms: i64,
) -> StreamTerminal {
    let exclusions = match spec.boxed_exclusions(JobKind::BoxedScript) {
        Ok(Some(list)) => EXCLUDED_TOOLS
            .into_iter()
            .map(str::to_owned)
            .chain(list.iter().cloned())
            .collect::<Vec<_>>(),
        Ok(None) => EXCLUDED_TOOLS.into_iter().map(str::to_owned).collect(),
        Err(err) => return StreamTerminal::LaunchFailed(err),
    };
    if *cancel_rx.borrow() {
        return StreamTerminal::Cancelled;
    }
    let _ = prune_finished(host, &job.session_id).await;
    let ensured = tokio::select! {
        biased;
        () = wait_cancelled(cancel_rx) => return StreamTerminal::Cancelled,
        () = tokio::time::sleep_until(deadline) => {
            let _ = crate::manage::request_stop(host, &job.id, false, "timeout").await;
            return StreamTerminal::Cancelled;
        }
        res = crate::sandbox::ensure(host, &job.session_id, true) => res,
    };
    let ensured = match ensured {
        Ok(ensured) => ensured,
        Err(err) => return StreamTerminal::LaunchFailed(err),
    };
    job.sandbox_service = Some(ensured.service.clone());
    job.sandbox_generation = ensured.generation.clone();
    let dir = format!("/tmp/dyna-jobs/{}", job.id);
    match claim_stream_launch(host, job, &dir).await {
        Ok(true) => {
            job.dir = Some(dir);
        }
        Ok(false) => return StreamTerminal::Cancelled,
        Err(err) => return StreamTerminal::LaunchFailed(err),
    }
    let script = spec.script.as_deref().unwrap_or(&job.command).to_owned();
    let open = BoxedStreamOpen {
        session_id: job.session_id.clone(),
        run_id: job.id.clone(),
        service: ensured.service,
        generation: ensured.generation,
        cwd: spec.cwd.clone(),
        script,
        ttl_ms,
    };
    let ctx = PumpContext {
        session_id: &job.session_id,
        run_id: &job.id,
        exclusions: &exclusions,
        handle,
        deadline,
    };
    open_and_pump(host, transport, open, &ctx, cancel_rx).await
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
