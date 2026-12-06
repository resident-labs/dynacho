use std::sync::atomic::{AtomicU64, Ordering};

use dyna_session_contracts::{
    BoxedRequestStatus, BoxedSubcallOutcome, BoxedSubcallRecord, BoxedToolCall,
    EVENT_BOXED_SUBCALL, TOPIC_BOXED_REQUEST_STATUS, TOPIC_BOXED_TOOL_CALL,
};
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void, decode, encode};

const MAX_SUBCALL_SUMMARY_CHARS: usize = 240;
static NEXT_SUBCALL_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct DispatchScope<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) run_id: &'a str,
    pub(crate) exclusions: &'a [String],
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

struct SubcallStart<'a> {
    session_id: &'a str,
    run_id: &'a str,
    subcall_id: String,
    tool: &'a str,
    started_at_ms: i64,
}

struct SubcallOutcomeData {
    outcome: BoxedSubcallOutcome,
    summary: String,
    error_code: Option<String>,
    file_path: Option<String>,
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
    let start = SubcallStart {
        session_id: scope.session_id,
        run_id: scope.run_id,
        subcall_id: next_subcall_id(started_at_ms),
        tool: &name,
        started_at_ms,
    };
    if tool_is_excluded(&name, scope.exclusions) {
        let err = HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        );
        append_subcall(host, start, error_data(BoxedSubcallOutcome::Denied, &err)).await;
        return Err(err);
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Err(err) = authorize_call(host, scope.session_id, &name, &arguments).await {
        append_subcall(host, start, error_data(BoxedSubcallOutcome::Denied, &err)).await;
        return Err(err);
    }
    invoke_and_record(host, scope, start, arguments).await
}

async fn invoke_and_record(
    host: &dyn Host,
    scope: &DispatchScope<'_>,
    start: SubcallStart<'_>,
    arguments: Value,
) -> Result<Value, HostError> {
    let invoke_req = InvokeToolReq {
        session_id: scope.session_id.to_owned(),
        tool_name: start.tool.to_owned(),
        arguments,
        parent_call_id: Some(scope.run_id.to_owned()),
    };
    match call_json::<_, InvokeToolRes>(host, services::TOOLS, "invoke", &invoke_req).await {
        Ok(res) => {
            let outcome = if res.ok {
                BoxedSubcallOutcome::Ok
            } else {
                BoxedSubcallOutcome::Failed
            };
            append_subcall(
                host,
                start,
                SubcallOutcomeData {
                    outcome,
                    summary: res.summary.clone(),
                    error_code: None,
                    file_path: res.file_path.clone(),
                },
            )
            .await;
            encode(&res)
        }
        Err(err) => {
            append_subcall(host, start, error_data(BoxedSubcallOutcome::Failed, &err)).await;
            Err(err)
        }
    }
}

fn next_subcall_id(started_at_ms: i64) -> String {
    let seq = NEXT_SUBCALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sub_{started_at_ms:x}_{seq:x}")
}

fn error_data(outcome: BoxedSubcallOutcome, err: &HostError) -> SubcallOutcomeData {
    SubcallOutcomeData {
        outcome,
        summary: err.message.clone(),
        error_code: Some(err.code.clone()),
        file_path: None,
    }
}

async fn append_subcall(host: &dyn Host, start: SubcallStart<'_>, data: SubcallOutcomeData) {
    let finished_at_ms = host.now_ms();
    let duration_ms =
        u64::try_from(finished_at_ms.saturating_sub(start.started_at_ms).max(0)).unwrap_or(0);
    let record = BoxedSubcallRecord {
        run_id: start.run_id.to_owned(),
        subcall_id: start.subcall_id,
        tool: start.tool.to_owned(),
        outcome: data.outcome,
        summary: sanitize_summary(&data.summary),
        started_at_ms: start.started_at_ms,
        finished_at_ms,
        duration_ms,
        error_code: data.error_code,
        file_path: data
            .file_path
            .as_deref()
            .map(sanitize_summary)
            .filter(|path| !path.is_empty()),
    };
    let Ok(payload) = encode(&record) else {
        return;
    };
    let req = AppendEventReq {
        session_id: start.session_id.to_owned(),
        kind: EVENT_BOXED_SUBCALL.to_owned(),
        payload,
    };
    let _ = call_void(host, services::SESSION, "append_event", &req).await;
}

fn sanitize_summary(raw: &str) -> String {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() <= MAX_SUBCALL_SUMMARY_CHARS {
        return out;
    }
    let mut truncated: String = out.chars().take(MAX_SUBCALL_SUMMARY_CHARS - 1).collect();
    truncated.push('…');
    truncated
}

async fn authorize_call(
    host: &dyn Host,
    session_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<(), HostError> {
    let call = BoxedToolCall {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.clone(),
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
