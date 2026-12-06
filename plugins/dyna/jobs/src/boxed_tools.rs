mod dispatch;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{RESULT_TAIL, TIMEOUT_CAP_MS, TOPIC_BOXED_TOOL_EXCLUSIONS};
use crate::store::{Job, JobKind, JobState, update};

pub(crate) const EXCLUDED_TOOLS: [&str; 2] = [crate::code::CODE_EXEC, crate::manifest::RUN_COMMAND];
const MAX_STREAM_OUTPUT_BYTES: usize = RESULT_TAIL * 32;
const CANCEL_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxedToolExclusions {
    pub session_id: String,
    #[serde(default)]
    pub excluded_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SandboxFrame {
    Stdout {
        chunk: String,
    },
    Stderr {
        chunk: String,
    },
    ToolReq {
        id: String,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Exit {
        code: i32,
        #[serde(default)]
        output_truncated: bool,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostFrame {
    ToolRes {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ToolFrameError>,
    },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFrameError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamTerminal {
    Exit { code: i32, output_truncated: bool },
    Cancelled,
    Failed { message: String },
    Disconnected,
}

pub struct BoxedStreamOpen {
    pub session_id: String,
    pub run_id: String,
    pub service: String,
    pub generation: Option<String>,
    pub cwd: Option<String>,
    pub script: String,
    pub ttl_ms: i64,
}

pub trait BoxedStream: Send {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>>;
    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>>;
    fn close(&mut self) -> HostFuture<'_, ()>;
}

pub trait BoxedStreamTransport: Send + Sync {
    fn available(&self) -> bool {
        true
    }

    fn open_stream<'a>(
        &'a self,
        req: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>>;
}

#[derive(Default)]
struct StreamOutput {
    bytes: Vec<u8>,
    dropped: usize,
    truncated: bool,
}

impl StreamOutput {
    fn append(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > MAX_STREAM_OUTPUT_BYTES {
            let excess = self.bytes.len() - MAX_STREAM_OUTPUT_BYTES;
            self.bytes.drain(..excess);
            self.dropped = self.dropped.saturating_add(excess);
            self.truncated = true;
        }
    }

    fn read_from(&self, offset: usize) -> Vec<u8> {
        let local = offset.saturating_sub(self.dropped);
        self.bytes.get(local..).unwrap_or(&[]).to_vec()
    }

    fn tail(&self, max_bytes: usize) -> Vec<u8> {
        let start = self.bytes.len().saturating_sub(max_bytes);
        self.bytes[start..].to_vec()
    }
}

pub(crate) struct RunHandle {
    cancel_tx: watch::Sender<bool>,
    done_tx: watch::Sender<Option<StreamTerminal>>,
    active: AtomicBool,
    output: Mutex<StreamOutput>,
}

impl RunHandle {
    fn new() -> Self {
        let (cancel_tx, _) = watch::channel(false);
        let (done_tx, _) = watch::channel(None);
        Self {
            cancel_tx,
            done_tx,
            active: AtomicBool::new(true),
            output: Mutex::new(StreamOutput::default()),
        }
    }

    fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    fn finish(&self, terminal: StreamTerminal) {
        self.active.store(false, Ordering::SeqCst);
        let _ = self.done_tx.send(Some(terminal));
    }

    pub(crate) fn terminal(&self) -> Option<StreamTerminal> {
        self.done_tx.borrow().clone()
    }

    pub(crate) async fn wait_terminal(&self) -> StreamTerminal {
        let mut rx = self.done_tx.subscribe();
        loop {
            if let Some(terminal) = rx.borrow().clone() {
                return terminal;
            }
            if rx.changed().await.is_err() {
                return StreamTerminal::Disconnected;
            }
        }
    }

    pub(crate) fn snapshot_output(&self) -> Vec<u8> {
        self.output
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .bytes
            .clone()
    }
}

#[derive(Default)]
pub(crate) struct BoxedRuns(Mutex<HashMap<(String, String), Arc<RunHandle>>>);

impl BoxedRuns {
    fn register(&self, session_id: &str, run_id: &str) -> Arc<RunHandle> {
        let handle = Arc::new(RunHandle::new());
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert((session_id.to_owned(), run_id.to_owned()), Arc::clone(&handle));
        handle
    }

    pub(crate) fn is_active(&self, session_id: &str, run_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(session_id.to_owned(), run_id.to_owned()))
            .is_some_and(|handle| handle.active.load(Ordering::SeqCst))
    }

    pub(crate) fn revoke(&self, session_id: &str, run_id: &str) -> bool {
        let handle = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(session_id.to_owned(), run_id.to_owned()))
            .cloned();
        if let Some(handle) = handle {
            handle.cancel();
            return true;
        }
        false
    }

    pub(crate) fn revoke_session(&self, session_id: &str) {
        let handles: Vec<Arc<RunHandle>> = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .filter(|((sid, _), _)| sid == session_id)
            .map(|(_, handle)| Arc::clone(handle))
            .collect();
        for handle in handles {
            handle.cancel();
        }
    }

    pub(crate) fn read_output(&self, session_id: &str, run_id: &str, offset: usize) -> Vec<u8> {
        let handle = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(session_id.to_owned(), run_id.to_owned()))
            .cloned();
        handle.map_or_else(Vec::new, |h| {
            h.output
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .read_from(offset)
        })
    }

    pub(crate) fn tail_output(&self, session_id: &str, run_id: &str, max_bytes: usize) -> Vec<u8> {
        let handle = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(session_id.to_owned(), run_id.to_owned()))
            .cloned();
        handle.map_or_else(Vec::new, |h| {
            h.output
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .tail(max_bytes)
        })
    }

    pub(crate) fn purge(&self, session_id: &str, run_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&(session_id.to_owned(), run_id.to_owned()));
    }
}

pub(crate) fn available(host: &dyn Host) -> bool {
    host.boxed_transport()
        .is_some_and(|transport| transport.available())
}

pub(crate) async fn tool_exclusions(
    host: &dyn Host,
    session_id: &str,
) -> Result<Vec<String>, HostError> {
    let query = BoxedToolExclusions {
        session_id: session_id.to_owned(),
        excluded_tools: Vec::new(),
    };
    let reply = host
        .emit(TOPIC_BOXED_TOOL_EXCLUSIONS, encode(&query)?)
        .await?;
    if reply.is_null() {
        return Ok(Vec::new());
    }
    let response: BoxedToolExclusions = decode(reply)?;
    Ok(response.excluded_tools)
}

pub(crate) fn revoke(host: &dyn Host, job: &Job) {
    if job.kind == JobKind::BoxedScript {
        host.boxed_runs().revoke(&job.session_id, &job.id);
    }
}

pub(crate) fn revoke_session(host: &dyn Host, session_id: &str) {
    host.boxed_runs().revoke_session(session_id);
}

pub(crate) struct StreamLaunch {
    pub(crate) service: String,
    pub(crate) generation: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) script: String,
    pub(crate) exclusions: Vec<String>,
}

pub(crate) fn start_run(
    host: &dyn Host,
    job: &Job,
    launch: StreamLaunch,
) -> Result<Arc<RunHandle>, HostError> {
    let transport = host.boxed_transport().ok_or_else(|| {
        HostError::new(
            "boxed_tools_unavailable",
            "Boxed tools stream transport is not available.",
        )
    })?;
    let ttl_ms = job
        .timeout_ms
        .unwrap_or(TIMEOUT_CAP_MS)
        .saturating_sub(host.now_ms().saturating_sub(job.started_ms))
        .clamp(1, TIMEOUT_CAP_MS);
    let handle = host.boxed_runs().register(&job.session_id, &job.id);
    let open = BoxedStreamOpen {
        session_id: job.session_id.clone(),
        run_id: job.id.clone(),
        service: launch.service,
        generation: launch.generation,
        cwd: launch.cwd,
        script: launch.script,
        ttl_ms,
    };
    let exclusions: Vec<String> = EXCLUDED_TOOLS
        .into_iter()
        .map(str::to_owned)
        .chain(launch.exclusions)
        .collect();
    let owner_host = host.clone_host();
    let owner_handle = Arc::clone(&handle);
    tokio::spawn(async move {
        run_owner(owner_host, transport, owner_handle, open, exclusions).await;
    });
    Ok(handle)
}

async fn run_owner(
    host: Arc<dyn Host>,
    transport: Arc<dyn BoxedStreamTransport>,
    handle: Arc<RunHandle>,
    open: BoxedStreamOpen,
    exclusions: Vec<String>,
) {
    let session_id = open.session_id.clone();
    let run_id = open.run_id.clone();
    let ttl = Duration::from_millis(u64::try_from(open.ttl_ms).unwrap_or(u64::MAX));
    let mut cancel_rx = handle.cancel_tx.subscribe();
    let terminal = if *cancel_rx.borrow() {
        StreamTerminal::Cancelled
    } else {
        open_and_pump(
            host.as_ref(),
            transport.as_ref(),
            &handle,
            OpenRun {
                open,
                exclusions: &exclusions,
                ttl,
            },
            &mut cancel_rx,
        )
        .await
    };
    let _ = crate::poll::settle_stream_terminal(host.as_ref(), &run_id, &terminal).await;
    handle.finish(terminal);
    let _ = session_id;
}

struct OpenRun<'a> {
    open: BoxedStreamOpen,
    exclusions: &'a [String],
    ttl: Duration,
}

async fn open_and_pump(
    host: &dyn Host,
    transport: &dyn BoxedStreamTransport,
    handle: &RunHandle,
    run: OpenRun<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> StreamTerminal {
    let session_id = run.open.session_id.clone();
    let run_id = run.open.run_id.clone();
    let opened = tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => return StreamTerminal::Cancelled,
        res = transport.open_stream(run.open) => res,
    };
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(err) => return StreamTerminal::Failed { message: err.message },
    };
    let _ = update(host, &run_id, |row| {
        (row.state == JobState::Launching).then(|| row.state = JobState::Running)
    })
    .await;
    let ctx = PumpContext {
        session_id: &session_id,
        run_id: &run_id,
        exclusions: run.exclusions,
        handle,
        ttl: run.ttl,
    };
    let terminal = pump_stream(host, &mut *stream, &ctx, cancel_rx).await;
    stream.close().await;
    terminal
}

struct PumpContext<'a> {
    session_id: &'a str,
    run_id: &'a str,
    exclusions: &'a [String],
    handle: &'a RunHandle,
    ttl: Duration,
}

async fn pump_stream(
    host: &dyn Host,
    stream: &mut dyn BoxedStream,
    ctx: &PumpContext<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> StreamTerminal {
    let deadline = tokio::time::Instant::now() + ctx.ttl;
    loop {
        if *cancel_rx.borrow() {
            return drain_after_cancel(stream, ctx.handle).await;
        }
        let next = tokio::select! {
            biased;
            () = wait_cancelled(cancel_rx) => return drain_after_cancel(stream, ctx.handle).await,
            () = tokio::time::sleep_until(deadline) => {
                let _ = crate::manage::request_stop(host, ctx.run_id, false, "timeout").await;
                return drain_after_cancel(stream, ctx.handle).await;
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
            ctx.handle
                .output
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .append(chunk.as_bytes());
            None
        }
        SandboxFrame::ToolReq { id, method, params } => {
            if *cancel_rx.borrow() {
                return Some(drain_after_cancel(stream, ctx.handle).await);
            }
            let scope = dispatch::DispatchScope {
                session_id: ctx.session_id,
                run_id: ctx.run_id,
                exclusions: ctx.exclusions,
            };
            let res = dispatch::dispatch_tool_request(host, &scope, &method, params).await;
            let reply = tool_res_frame(id, res);
            if stream.send_frame(reply).await.is_err() {
                return Some(StreamTerminal::Disconnected);
            }
            None
        }
        SandboxFrame::Exit {
            code,
            output_truncated,
        } => {
            if output_truncated {
                ctx.handle
                    .output
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .truncated = true;
            }
            Some(StreamTerminal::Exit {
                code,
                output_truncated,
            })
        }
        SandboxFrame::Failed { message } => Some(StreamTerminal::Failed { message }),
    }
}

async fn drain_after_cancel(stream: &mut dyn BoxedStream, handle: &RunHandle) -> StreamTerminal {
    if stream.send_frame(HostFrame::Cancel).await.is_err() {
        return StreamTerminal::Disconnected;
    }
    let deadline = tokio::time::Instant::now() + CANCEL_GRACE;
    loop {
        let next = tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => return StreamTerminal::Disconnected,
            frame = stream.next_frame() => frame,
        };
        match next {
            Ok(Some(SandboxFrame::Stdout { chunk })) | Ok(Some(SandboxFrame::Stderr { chunk })) => {
                handle
                    .output
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .append(chunk.as_bytes());
            }
            Ok(Some(SandboxFrame::Exit { .. })) => return StreamTerminal::Cancelled,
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
