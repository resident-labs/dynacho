use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_session_contracts::{
    BoxedRequestStatus, BoxedToolCall, TOPIC_BOXED_REQUEST_STATUS, TOPIC_BOXED_TOOL_CALL,
};
use nacho_contracts::compute::{ComputeCapability, ComputeInvokeReq};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::host::{Host, HostError, HostFuture, call_json, decode, encode};
use crate::manifest::{RESULT_TAIL, TIMEOUT_CAP_MS, TOPIC_BOXED_TOOL_EXCLUSIONS};
use crate::shell::{Completion, ExitInfo, Place};
use crate::store::{Job, JobKind};

pub(crate) const EXCLUDED_TOOLS: [&str; 2] = [crate::code::CODE_EXEC, crate::manifest::RUN_COMMAND];
const TOOLS_EXT_NS: &str = "tools_ext";
const MAX_STREAM_OUTPUT_BYTES: usize = RESULT_TAIL * 4;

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

pub struct BoxedStreamOpen {
    pub session_id: String,
    pub run_id: String,
    pub service: String,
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
pub(crate) struct BoxedRuns(Mutex<HashMap<(String, String), Arc<Notify>>>);

impl BoxedRuns {
    fn register(&self, session_id: &str, run_id: &str) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        let mut runs = self.0.lock().unwrap_or_else(|err| err.into_inner());
        runs.insert(
            (session_id.to_owned(), run_id.to_owned()),
            Arc::clone(&notify),
        );
        notify
    }

    fn remove(&self, session_id: &str, run_id: &str) {
        let mut runs = self.0.lock().unwrap_or_else(|err| err.into_inner());
        runs.remove(&(session_id.to_owned(), run_id.to_owned()));
    }

    pub(crate) fn revoke(&self, session_id: &str, run_id: &str) -> bool {
        let removed = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&(session_id.to_owned(), run_id.to_owned()));
        if let Some(notify) = removed {
            notify.notify_waiters();
            return true;
        }
        false
    }

    pub(crate) fn revoke_session(&self, session_id: &str) {
        let mut notifies = Vec::new();
        {
            let mut runs = self.0.lock().unwrap_or_else(|err| err.into_inner());
            runs.retain(|(sid, _), notify| {
                if sid == session_id {
                    notifies.push(Arc::clone(notify));
                    false
                } else {
                    true
                }
            });
        }
        for notify in notifies {
            notify.notify_waiters();
        }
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

pub(crate) enum StreamOutcome {
    Completed(Completion),
    Cancelled,
    Unconfirmed,
}

pub(crate) async fn run_stream(
    host: &dyn Host,
    job: &Job,
    place: Place<'_>,
    script: &str,
    exclusions: &[String],
) -> Result<StreamOutcome, HostError> {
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
    let mut stream = transport
        .open_stream(BoxedStreamOpen {
            session_id: job.session_id.clone(),
            run_id: job.id.clone(),
            service: place.service.to_owned(),
            cwd: place.cwd.map(str::to_owned),
            script: script.to_owned(),
            ttl_ms,
        })
        .await?;
    let cancel = host.boxed_runs().register(&job.session_id, &job.id);
    let all_exclusions: Vec<String> = EXCLUDED_TOOLS
        .into_iter()
        .map(str::to_owned)
        .chain(exclusions.iter().cloned())
        .collect();
    let outcome = pump_stream(
        host,
        &mut *stream,
        StreamContext {
            session_id: &job.session_id,
            exclusions: &all_exclusions,
            cancel: &cancel,
            ttl: Duration::from_millis(u64::try_from(ttl_ms).unwrap_or(u64::MAX)),
        },
    )
    .await;
    host.boxed_runs().remove(&job.session_id, &job.id);
    stream.close().await;
    outcome
}

struct StreamContext<'a> {
    session_id: &'a str,
    exclusions: &'a [String],
    cancel: &'a Notify,
    ttl: Duration,
}

async fn pump_stream(
    host: &dyn Host,
    stream: &mut dyn BoxedStream,
    ctx: StreamContext<'_>,
) -> Result<StreamOutcome, HostError> {
    let deadline = tokio::time::Instant::now() + ctx.ttl;
    let mut output = Vec::new();
    loop {
        let frame = tokio::select! {
            biased;
            () = ctx.cancel.notified() => {
                let _ = stream.send_frame(HostFrame::Cancel).await;
                return Ok(StreamOutcome::Cancelled);
            }
            () = tokio::time::sleep_until(deadline) => {
                let _ = stream.send_frame(HostFrame::Cancel).await;
                return Ok(StreamOutcome::Cancelled);
            }
            next = stream.next_frame() => next?,
        };
        match frame {
            Some(SandboxFrame::Stdout { chunk }) | Some(SandboxFrame::Stderr { chunk }) => {
                append_bounded(&mut output, chunk.as_bytes());
            }
            Some(SandboxFrame::ToolReq { id, method, params }) => {
                let res =
                    dispatch_tool_request(host, ctx.session_id, ctx.exclusions, &method, params)
                        .await;
                let reply = tool_res_frame(id, res);
                if stream.send_frame(reply).await.is_err() {
                    return Ok(StreamOutcome::Unconfirmed);
                }
            }
            Some(SandboxFrame::Exit { code }) => {
                return Ok(StreamOutcome::Completed(Completion {
                    info: ExitInfo {
                        code,
                        ended_ms: Some(host.now_ms()),
                    },
                    output,
                }));
            }
            None => return Ok(StreamOutcome::Unconfirmed),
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

fn append_bounded(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(bytes);
    if buf.len() > MAX_STREAM_OUTPUT_BYTES {
        let drop_len = buf.len() - MAX_STREAM_OUTPUT_BYTES;
        buf.drain(..drop_len);
    }
}

pub(crate) async fn dispatch_tool_request(
    host: &dyn Host,
    session_id: &str,
    exclusions: &[String],
    method: &str,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        "tools/list" => list_boxed_tools(host, exclusions).await,
        "tools/call" => call_boxed_tool(host, session_id, exclusions, params).await,
        "requests/status" => request_status(host, session_id, params).await,
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown boxed tools method {method}"),
        )),
    }
}

async fn list_boxed_tools(host: &dyn Host, exclusions: &[String]) -> Result<Value, HostError> {
    let req = ListToolsReq { session_id: None };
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

async fn call_boxed_tool(
    host: &dyn Host,
    session_id: &str,
    exclusions: &[String],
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
    if tool_is_excluded(&name, exclusions) {
        return Err(HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        ));
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: name,
        arguments,
    };
    authorize_call(host, &req).await?;
    let res = invoke_bypassing_tool_mode(host, &req).await?;
    encode(&res)
}

async fn authorize_call(host: &dyn Host, req: &InvokeToolReq) -> Result<(), HostError> {
    let call = BoxedToolCall {
        session_id: req.session_id.clone(),
        tool_name: req.tool_name.clone(),
        arguments: req.arguments.clone(),
        denial: None,
    };
    let reply = host.emit(TOPIC_BOXED_TOOL_CALL, encode(&call)?).await?;
    if reply.is_null() {
        return Ok(());
    }
    match decode::<BoxedToolCall>(reply)?.denial {
        Some(denial) => Err(HostError::new("tool_excluded", denial)),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
struct StoredTool {
    service: String,
    def: ToolDef,
}

async fn invoke_bypassing_tool_mode(
    host: &dyn Host,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    if let Some(service) = registered_tool_service(host, &req.tool_name).await? {
        let value = host.call(&service, "invoke_tool", encode(req)?).await?;
        return Ok(
            serde_json::from_value::<InvokeToolRes>(value.clone()).unwrap_or_else(|_| {
                InvokeToolRes {
                    ok: true,
                    summary: format!("{} completed", req.tool_name),
                    output: value.to_string(),
                    file_path: None,
                    additions: 0,
                    deletions: 0,
                    backend_used: None,
                    exit_code: None,
                }
            }),
        );
    }
    if let Some(capability) = builtin_compute_capability(&req.tool_name) {
        let invoke_req = ComputeInvokeReq {
            request: req.clone(),
            min_tier: None,
            required_capabilities: vec![capability],
        };
        return call_json(host, services::COMPUTE, "invoke_tool", &invoke_req).await;
    }
    Err(HostError::new(
        "unknown_tool",
        format!("tool {} is not registered", req.tool_name),
    ))
}

async fn registered_tool_service(
    host: &dyn Host,
    tool_name: &str,
) -> Result<Option<String>, HostError> {
    let req = KvListReq {
        namespace: TOOLS_EXT_NS.to_owned(),
        prefix: String::new(),
    };
    let listed: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    Ok(listed
        .entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<StoredTool>(entry.value).ok())
        .find(|stored| stored.def.name == tool_name)
        .map(|stored| stored.service))
}

fn builtin_compute_capability(name: &str) -> Option<ComputeCapability> {
    match name {
        "read_file" | "write_file" | "edit_file" | "list_files" | "search_files" => {
            Some(ComputeCapability::WorkspaceFiles)
        }
        _ => None,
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
