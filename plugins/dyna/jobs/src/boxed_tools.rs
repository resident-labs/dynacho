mod dispatch;
pub(crate) mod images;
mod pump;

pub(crate) use dispatch::SubcallSink;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dyna_session_contracts::{
    BoxedToolExclusions, BoxedToolExclusionsQuery, BoxedToolExclusionsStatus,
    METHOD_SESSION_RUNTIME_KIND, SESSION_TREE, SessionRuntimeKind, SessionRuntimeKindReq,
    SessionRuntimeKindRes, TOPIC_BOXED_TOOL_EXCLUSIONS,
};
use nacho_contracts::llm::ImageAttachment;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{RESULT_TAIL, TIMEOUT_CAP_MS};
use crate::store::{Job, JobKind, LaunchSpec};

pub(crate) const EXCLUDED_TOOLS: [&str; 2] = [crate::code::CODE_EXEC, crate::manifest::RUN_COMMAND];
const MAX_STREAM_OUTPUT_BYTES: usize = RESULT_TAIL * 32;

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
    Cancelled,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamTerminal {
    Exit { code: i32, output_truncated: bool },
    Cancelled,
    Failed { message: String },
    Disconnected,
    LaunchFailed(HostError),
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

pub(crate) struct StreamRead {
    pub(crate) bytes: Vec<u8>,
    pub(crate) actual_start: usize,
    pub(crate) skipped_bytes: usize,
}

#[derive(Default)]
struct StreamOutput {
    bytes: Vec<u8>,
    dropped_bytes: usize,
    truncated: bool,
}

impl StreamOutput {
    fn append(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > MAX_STREAM_OUTPUT_BYTES {
            let excess = self.bytes.len() - MAX_STREAM_OUTPUT_BYTES;
            self.bytes.drain(..excess);
            self.dropped_bytes = self.dropped_bytes.saturating_add(excess);
            self.truncated = true;
        }
    }

    fn read_page_from(&self, requested_offset: usize) -> StreamRead {
        if requested_offset < self.dropped_bytes {
            StreamRead {
                bytes: self.bytes.clone(),
                actual_start: self.dropped_bytes,
                skipped_bytes: self.dropped_bytes - requested_offset,
            }
        } else {
            let local = requested_offset - self.dropped_bytes;
            StreamRead {
                bytes: self.bytes.get(local..).unwrap_or(&[]).to_vec(),
                actual_start: requested_offset,
                skipped_bytes: 0,
            }
        }
    }

    fn tail(&self, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let start = self.bytes.len().saturating_sub(max_bytes);
        let abs_start = u64::try_from(self.dropped_bytes.saturating_add(start)).unwrap_or(u64::MAX);
        let cut = start > 0 || self.truncated;
        (self.bytes[start..].to_vec(), abs_start, cut)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TerminalOutcome {
    Persisted(StreamTerminal),
    PersistFailed {
        observed: StreamTerminal,
        message: String,
    },
}

impl TerminalOutcome {
    pub(crate) fn observed(&self) -> StreamTerminal {
        match self {
            Self::Persisted(terminal)
            | Self::PersistFailed {
                observed: terminal, ..
            } => terminal.clone(),
        }
    }
}

pub(crate) struct RunHandle {
    cancel_tx: watch::Sender<bool>,
    _cancel_rx: watch::Receiver<bool>,
    done_tx: watch::Sender<Option<TerminalOutcome>>,
    _done_rx: watch::Receiver<Option<TerminalOutcome>>,
    output: Mutex<StreamOutput>,
    images: Mutex<images::RunImages>,
}

impl RunHandle {
    fn new() -> Self {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(None);
        Self {
            cancel_tx,
            _cancel_rx: cancel_rx,
            done_tx,
            _done_rx: done_rx,
            output: Mutex::new(StreamOutput::default()),
            images: Mutex::new(images::RunImages::default()),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel_tx.send_replace(true);
    }

    pub(crate) fn return_image(&self, run_id: &str, params: Value) -> Result<Value, HostError> {
        self.images
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .add(run_id, params)
    }

    pub(crate) fn take_inline_images(&self) -> Vec<ImageAttachment> {
        self.images
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take_inline()
    }

    pub(crate) fn discard_images(&self) -> usize {
        self.images
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .discard()
    }

    pub(crate) fn subscribe_cancel(&self) -> watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    pub(crate) fn append_output(&self, chunk: &[u8]) {
        self.output
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .append(chunk);
    }

    pub(crate) fn mark_truncated(&self) {
        self.output
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .truncated = true;
    }

    pub(crate) fn finish(&self, outcome: TerminalOutcome) {
        self.done_tx.send_replace(Some(outcome));
    }

    pub(crate) fn outcome(&self) -> Option<TerminalOutcome> {
        self.done_tx.borrow().clone()
    }

    pub(crate) fn terminal(&self) -> Option<StreamTerminal> {
        self.done_tx.borrow().as_ref().map(TerminalOutcome::observed)
    }

    pub(crate) async fn wait_outcome(&self) -> TerminalOutcome {
        let mut rx = self.done_tx.subscribe();
        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return TerminalOutcome::Persisted(StreamTerminal::Disconnected);
            }
        }
    }

    pub(crate) fn snapshot_output(&self) -> (Vec<u8>, bool) {
        let out = self.output.lock().unwrap_or_else(|err| err.into_inner());
        (out.bytes.clone(), out.truncated)
    }

    pub(crate) fn tail_snapshot(&self, max_bytes: usize) -> (Vec<u8>, u64, bool) {
        let out = self.output.lock().unwrap_or_else(|err| err.into_inner());
        out.tail(max_bytes)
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

    pub(crate) fn get(&self, session_id: &str, run_id: &str) -> Option<Arc<RunHandle>> {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(session_id.to_owned(), run_id.to_owned()))
            .cloned()
    }

    pub(crate) fn discard_images(&self, session_id: &str, run_id: &str) {
        if let Some(handle) = self.get(session_id, run_id) {
            handle.discard_images();
        }
    }

    pub(crate) fn revoke(&self, session_id: &str, run_id: &str) -> bool {
        if let Some(handle) = self.get(session_id, run_id) {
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

    pub(crate) fn revoke_all(&self) {
        let handles: Vec<Arc<RunHandle>> = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .values()
            .cloned()
            .collect();
        for handle in handles {
            handle.cancel();
        }
    }

    pub(crate) fn read_page(
        &self,
        session_id: &str,
        run_id: &str,
        offset: usize,
    ) -> Option<StreamRead> {
        let handle = self.get(session_id, run_id)?;
        let out = handle.output.lock().unwrap_or_else(|err| err.into_inner());
        Some(out.read_page_from(offset))
    }

    pub(crate) fn tail_snapshot(
        &self,
        session_id: &str,
        run_id: &str,
        max_bytes: usize,
    ) -> Option<(Vec<u8>, u64, bool)> {
        let handle = self.get(session_id, run_id)?;
        let out = handle.output.lock().unwrap_or_else(|err| err.into_inner());
        Some(out.tail(max_bytes))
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

async fn session_runtime_kind(
    host: &dyn Host,
    session_id: &str,
) -> Result<SessionRuntimeKind, HostError> {
    let req = SessionRuntimeKindReq {
        session_id: session_id.to_owned(),
    };
    let val = host
        .call(SESSION_TREE, METHOD_SESSION_RUNTIME_KIND, encode(&req)?)
        .await?;
    let res: SessionRuntimeKindRes = decode(val)?;
    Ok(res.kind)
}

pub(crate) async fn tool_exclusions(
    host: &dyn Host,
    session_id: &str,
) -> Result<Vec<String>, HostError> {
    if session_runtime_kind(host, session_id).await? == SessionRuntimeKind::Native {
        return Ok(Vec::new());
    }
    let query = BoxedToolExclusionsQuery {
        session_id: session_id.to_owned(),
    };
    let reply = host
        .emit(TOPIC_BOXED_TOOL_EXCLUSIONS, encode(&query)?)
        .await
        .map_err(|err| {
            HostError::new(
                "acp_policy_unavailable",
                format!("Failed to load ACP boxed tool exclusions: {}", err.message),
            )
        })?;
    let response: BoxedToolExclusions = decode(reply).map_err(|err| {
        HostError::new(
            "acp_policy_unavailable",
            format!(
                "Incomplete or invalid ACP boxed tool exclusions reply: {}",
                err.message
            ),
        )
    })?;
    if response.session_id != session_id {
        return Err(HostError::new(
            "acp_policy_unavailable",
            "ACP boxed tool exclusions reply did not match this session.",
        ));
    }
    match response.status {
        BoxedToolExclusionsStatus::Bound { policy_exclusions } => Ok(policy_exclusions),
        BoxedToolExclusionsStatus::Denied { reason } => {
            Err(HostError::new("acp_policy_unavailable", reason))
        }
    }
}

pub(crate) fn discard_images(host: &dyn Host, job: &Job) {
    if job.kind == JobKind::BoxedScript {
        host.boxed_runs().discard_images(&job.session_id, &job.id);
    }
}

pub(crate) fn revoke(host: &dyn Host, job: &Job) {
    if job.kind == JobKind::BoxedScript {
        host.boxed_runs().revoke(&job.session_id, &job.id);
    }
}

pub(crate) fn revoke_session(host: &dyn Host, session_id: &str) {
    host.boxed_runs().revoke_session(session_id);
}

pub(crate) fn require_transport(host: &dyn Host) -> Result<Arc<dyn BoxedStreamTransport>, HostError> {
    host.boxed_transport()
        .filter(|transport| transport.available())
        .ok_or_else(|| {
            HostError::new(
                "boxed_tools_unavailable",
                "Boxed tools stream transport is not available.",
            )
        })
}

pub(crate) fn spawn_run(
    host: &dyn Host,
    transport: Arc<dyn BoxedStreamTransport>,
    job: &Job,
    spec: LaunchSpec,
) -> Arc<RunHandle> {
    let ttl_ms = job
        .timeout_ms
        .unwrap_or(TIMEOUT_CAP_MS)
        .saturating_sub(host.now_ms().saturating_sub(job.started_ms))
        .clamp(1, TIMEOUT_CAP_MS);
    let handle = host.boxed_runs().register(&job.session_id, &job.id);
    let owner_host = host.clone_host();
    let owner_handle = Arc::clone(&handle);
    let owned_job = job.clone();
    tokio::spawn(async move {
        pump::run_owner(pump::OwnerArgs {
            host: owner_host,
            transport,
            handle: owner_handle,
            job: owned_job,
            spec,
            ttl_ms,
        })
        .await;
    });
    handle
}
