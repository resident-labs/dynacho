use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_session_contracts::{
    BoxedRequestStatus, BoxedSubcallOutcome, BoxedSubcallRecord, BoxedToolCall,
    EVENT_BOXED_SUBCALL, TOPIC_BOXED_REQUEST_STATUS, TOPIC_BOXED_TOOL_CALL,
};
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::host::{Host, HostError, call_json, call_void, decode, encode};

const MAX_TOOL_NAME_LEN: usize = 128;
pub(crate) const SUBCALL_QUEUE_CAPACITY: usize = 64;
const SUBCALL_APPEND_TIMEOUT: Duration = Duration::from_secs(5);
static NEXT_SUBCALL_SEQ: AtomicU64 = AtomicU64::new(0);

struct ActiveSink {
    tx: mpsc::Sender<(String, BoxedSubcallRecord)>,
    task: tokio::task::JoinHandle<()>,
}

enum SinkState {
    Idle,
    Active(ActiveSink),
    Closed,
}

pub(crate) struct SubcallSink(Mutex<SinkState>);

impl Default for SubcallSink {
    fn default() -> Self {
        Self(Mutex::new(SinkState::Idle))
    }
}

impl SubcallSink {
    pub(crate) fn shutdown(&self) {
        let mut guard = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let SinkState::Active(active) = std::mem::replace(&mut *guard, SinkState::Closed) {
            drop(active.tx);
            active.task.abort();
        }
    }

    pub(crate) fn try_send(
        &self,
        host: &dyn Host,
        session_id: String,
        record: BoxedSubcallRecord,
    ) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(|err| err.into_inner());
        match &*guard {
            SinkState::Closed => false,
            SinkState::Active(active) => active.tx.try_send((session_id, record)).is_ok(),
            SinkState::Idle => {
                let (tx, rx) =
                    mpsc::channel::<(String, BoxedSubcallRecord)>(SUBCALL_QUEUE_CAPACITY);
                let accepted = tx.try_send((session_id, record)).is_ok();
                let task = spawn_drainer(host.clone_host(), rx);
                *guard = SinkState::Active(ActiveSink { tx, task });
                accepted
            }
        }
    }
}

impl Drop for SubcallSink {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_drainer(
    host: Arc<dyn Host>,
    mut rx: mpsc::Receiver<(String, BoxedSubcallRecord)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some((session_id, record)) = rx.recv().await {
            let Ok(payload) = encode(&record) else {
                continue;
            };
            let req = AppendEventReq {
                session_id,
                kind: EVENT_BOXED_SUBCALL.to_owned(),
                payload,
            };
            let _ = tokio::time::timeout(
                SUBCALL_APPEND_TIMEOUT,
                call_void(host.as_ref(), services::SESSION, "append_event", &req),
            )
            .await;
        }
    })
}

pub(crate) struct DispatchScope<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) run_id: &'a str,
    pub(crate) exclusions: &'a [String],
    pub(crate) handle: &'a super::RunHandle,
}

pub(crate) async fn dispatch_tool_request(
    host: &dyn Host,
    scope: &DispatchScope<'_>,
    method: &str,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        "tools/list" => {
            list_boxed_tools(host, scope.session_id, scope.run_id, scope.exclusions).await
        }
        "tools/call" => call_boxed_tool(host, scope, params).await,
        "images/return" => scope.handle.return_image(scope.run_id, params),
        "requests/status" => request_status(host, scope.session_id, params).await,
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown boxed tools method {method}"),
        )),
    }
}

async fn list_boxed_tools(
    host: &dyn Host,
    session_id: &str,
    run_id: &str,
    exclusions: &[String],
) -> Result<Value, HostError> {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        parent_call_id: Some(run_id.to_owned()),
    };
    let mut listed: ListToolsRes = call_json(host, services::TOOLS, "list_defs", &req).await?;
    listed
        .tools
        .retain(|def| !tool_is_excluded(&def.name, exclusions));
    let tools: Vec<Value> = listed
        .tools
        .into_iter()
        .map(|def| {
            json!({
                "name": def.name,
                "description": def.description,
                "inputSchema": def.parameters,
            })
        })
        .collect();
    Ok(json!({ "tools": tools }))
}

enum AuthFailure {
    Denied(HostError),
    HookError(HostError),
}

async fn call_boxed_tool(
    host: &dyn Host,
    scope: &DispatchScope<'_>,
    params: Value,
) -> Result<Value, HostError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err(HostError::new("invalid_params", "tool name is required"));
    }
    let started_at_ms = host.now_ms();
    if tool_is_excluded(&name, scope.exclusions) {
        record_subcall(host, scope, &name, started_at_ms, BoxedSubcallOutcome::Denied);
        return Err(HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        ));
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Err(failure) = authorize_call(host, scope.session_id, &name, &arguments).await {
        let (outcome, err) = match failure {
            AuthFailure::Denied(err) => (BoxedSubcallOutcome::Denied, err),
            AuthFailure::HookError(err) => (BoxedSubcallOutcome::Error, err),
        };
        record_subcall(host, scope, &name, started_at_ms, outcome);
        return Err(err);
    }
    let invoke_req = InvokeToolReq {
        session_id: scope.session_id.to_owned(),
        tool_name: name.clone(),
        arguments,
        parent_call_id: Some(scope.run_id.to_owned()),
    };
    match call_json::<_, InvokeToolRes>(host, services::TOOLS, "invoke", &invoke_req).await {
        Ok(mut res) => {
            let outcome = if res.ok {
                BoxedSubcallOutcome::Ok
            } else {
                BoxedSubcallOutcome::Error
            };
            record_subcall(host, scope, &name, started_at_ms, outcome);
            strip_subcall_images(&mut res);
            encode(&res)
        }
        Err(err) => {
            record_subcall(host, scope, &name, started_at_ms, BoxedSubcallOutcome::Error);
            Err(err)
        }
    }
}

fn strip_subcall_images(res: &mut InvokeToolRes) {
    if res.images.is_empty() {
        return;
    }
    let count = res.images.len();
    res.images.clear();
    let note = if count == 1 {
        "[1 image omitted from nested tool call result]".to_owned()
    } else {
        format!("[{count} images omitted from nested tool call result]")
    };
    if res.output.trim().is_empty() {
        res.output = note;
    } else {
        res.output.push('\n');
        res.output.push_str(&note);
    }
}

fn record_subcall(
    host: &dyn Host,
    scope: &DispatchScope<'_>,
    tool: &str,
    started_at_ms: i64,
    outcome: BoxedSubcallOutcome,
) {
    if !is_safe_tool_name(tool) {
        return;
    }
    let finished_at_ms = host.now_ms();
    let duration_ms =
        u64::try_from(finished_at_ms.saturating_sub(started_at_ms).max(0)).unwrap_or(0);
    let record = BoxedSubcallRecord {
        run_id: scope.run_id.to_owned(),
        subcall_id: next_subcall_id(started_at_ms),
        tool: tool.to_owned(),
        outcome,
        started_at_ms,
        finished_at_ms,
        duration_ms,
    };
    let _ = host
        .subcall_sink()
        .try_send(host, scope.session_id.to_owned(), record);
}

fn is_safe_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

fn next_subcall_id(started_at_ms: i64) -> String {
    let seq = NEXT_SUBCALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sub_{started_at_ms:x}_{seq:x}")
}

async fn authorize_call(
    host: &dyn Host,
    session_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<(), AuthFailure> {
    let call = BoxedToolCall {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.clone(),
        denial: None,
    };
    let encoded = encode(&call).map_err(AuthFailure::HookError)?;
    let reply = host
        .emit(TOPIC_BOXED_TOOL_CALL, encoded)
        .await
        .map_err(AuthFailure::HookError)?;
    if reply.is_null() {
        return Ok(());
    }
    let decoded = decode::<BoxedToolCall>(reply).map_err(AuthFailure::HookError)?;
    match decoded.denial {
        Some(denial) => Err(AuthFailure::Denied(HostError::new("tool_excluded", denial))),
        None => Ok(()),
    }
}

async fn request_status(
    host: &dyn Host,
    session_id: &str,
    params: Value,
) -> Result<Value, HostError> {
    #[derive(Deserialize)]
    struct Params {
        id: String,
    }

    let Params { id } = decode(params)?;
    let query = BoxedRequestStatus {
        session_id: session_id.to_owned(),
        id,
        outcome: None,
    };
    let reply = host
        .emit(TOPIC_BOXED_REQUEST_STATUS, encode(&query)?)
        .await?;
    let status: BoxedRequestStatus = decode(reply)?;
    if status.session_id != query.session_id || status.id != query.id {
        return Err(HostError::new(
            "request_status_mismatch",
            "Request status did not match this query.",
        ));
    }
    let outcome = status.outcome.ok_or_else(|| {
        HostError::new(
            "request_status_unavailable",
            "Request status is unavailable.",
        )
    })?;
    encode(&outcome)
}

fn tool_is_excluded(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(prefix) = trimmed.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == trimmed
        }
    })
}
