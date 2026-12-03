use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::session::{AppendEventReq, SessionEvent};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, kv_delete, kv_put};
use crate::manifest::SESSION_SERVICE;
use crate::mcp::ToolCallTelemetry;

pub(crate) const STREAM_NS: &str = "loop_stream";
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub(crate) struct TurnProjection {
    pub segment_text: String,
    pub steps: u32,
    pub call_names: HashMap<String, String>,
    pub mcp_telemetry: Option<Arc<Mutex<VecDeque<ToolCallTelemetry>>>>,
    pub last_stream_flush: Option<Instant>,
}

pub(crate) async fn project_update<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    update: &Value,
    state: &mut TurnProjection,
) -> Result<(), HostError> {
    let body = update.get("update").unwrap_or(update);
    let kind = body
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "agent_message_chunk" => project_delta(host, session_id, body, state).await,
        "agent_thought_chunk" => project_thinking(host, session_id, body).await,
        "tool_call" => project_tool_call(host, session_id, body, state).await,
        "tool_call_update" => project_tool_result(host, session_id, body, state).await,
        _ => Ok(()),
    }
}

pub(crate) async fn flush_partial_assistant<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    state: &TurnProjection,
) -> Result<(), HostError> {
    if !state.segment_text.trim().is_empty() {
        append_event(
            host,
            session_id,
            "assistant_message",
            json!({ "role": "assistant", "content": &state.segment_text }),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn clear_stream<H: Host + ?Sized>(host: &H, session_id: &str) {
    let _ = kv_delete(host, STREAM_NS, session_id).await;
}

pub(crate) async fn emit_ui_updated<H: Host + ?Sized>(host: &H, session_id: &str) {
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "session_id": session_id }))
        .await;
}

async fn project_delta<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
    state: &mut TurnProjection,
) -> Result<(), HostError> {
    let text = extract_text(body);
    if text.is_empty() {
        return Ok(());
    }
    state.segment_text.push_str(text);
    let should_flush = state
        .last_stream_flush
        .is_none_or(|prev| prev.elapsed() >= STREAM_FLUSH_INTERVAL);
    if should_flush {
        let _ = kv_put(host, STREAM_NS, session_id, &state.segment_text).await;
        emit_ui_updated(host, session_id).await;
        state.last_stream_flush = Some(Instant::now());
    }
    Ok(())
}

async fn project_thinking<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
) -> Result<(), HostError> {
    let text = extract_text(body);
    if text.is_empty() {
        return Ok(());
    }
    let _ = host
        .emit(
            topics::AGENT_THINKING,
            json!({ "session_id": session_id, "text": text }),
        )
        .await;
    Ok(())
}

async fn project_tool_call<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
    state: &mut TurnProjection,
) -> Result<(), HostError> {
    if !state.segment_text.trim().is_empty() {
        let prelude = std::mem::take(&mut state.segment_text);
        clear_stream(host, session_id).await;
        state.last_stream_flush = None;
        append_event(
            host,
            session_id,
            "assistant_message",
            json!({ "role": "assistant", "content": prelude }),
        )
        .await?;
    }
    state.steps = state.steps.saturating_add(1);
    let call_id = body
        .get("toolCallId")
        .or_else(|| body.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = body
        .get("title")
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !call_id.is_empty() && !name.is_empty() {
        state
            .call_names
            .insert(call_id.to_owned(), name.to_owned());
    }
    let arguments = body
        .get("rawInput")
        .or_else(|| body.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    let payload = json!({
        "call_id": call_id,
        "name": name,
        "arguments": arguments,
    });
    append_event(host, session_id, "tool_call", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_CALL, payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(())
}

async fn project_tool_result<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
    state: &mut TurnProjection,
) -> Result<(), HostError> {
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(status, "completed" | "failed") {
        return Ok(());
    }
    let call_id = body
        .get("toolCallId")
        .or_else(|| body.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_output = body
        .get("rawOutput")
        .or_else(|| body.get("content"))
        .cloned()
        .unwrap_or(Value::Null);
    let ok = status == "completed";
    let result = normalize_tool_result(ok, raw_output);
    if ok && result["output"].as_str() == Some("") {
        eprintln!(
            "[dyna.acp-agent][debug] empty successful tool result: rawOutput={} content={}",
            output_shape(body.get("rawOutput")),
            output_shape(body.get("content")),
        );
    }
    let name = state.call_names.remove(call_id).or_else(|| {
        body.get("title")
            .or_else(|| body.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let telemetry = take_telemetry(state, name.as_deref());
    let payload = build_tool_result_payload(call_id, ok, result, name, telemetry);
    append_event(host, session_id, "tool_result", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_RESULT, payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(())
}

fn output_shape(value: Option<&Value>) -> &'static str {
    match value {
        None => "absent",
        Some(Value::Null) => "null",
        Some(Value::String(text)) if text.is_empty() => "empty",
        Some(Value::Array(items)) if items.is_empty() => "empty",
        Some(Value::Object(fields)) if fields.is_empty() => "empty",
        Some(Value::Object(fields)) if fields.contains_key("output") => {
            let output = output_shape(fields.get("output"));
            let summary = output_shape(fields.get("summary"));
            if output == "non-empty" || summary == "non-empty" {
                "non-empty"
            } else {
                "empty"
            }
        }
        Some(_) => "non-empty",
    }
}

fn bare_tool_name(name: &str) -> &str {
    let name = name.strip_prefix("Run ").unwrap_or(name);
    name.strip_prefix("mcp__sandbox__")
        .or_else(|| name.strip_prefix("mcp_sandbox_"))
        .or_else(|| name.strip_prefix("mcp_box_"))
        .or_else(|| name.strip_prefix("sandbox_"))
        .or_else(|| name.strip_prefix("sandbox:"))
        .or_else(|| name.strip_prefix("sandbox/"))
        .unwrap_or(name)
}

fn take_telemetry(state: &TurnProjection, name: Option<&str>) -> Option<ToolCallTelemetry> {
    let queue = state.mcp_telemetry.as_ref()?;
    let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
    match name.map(bare_tool_name) {
        Some(target) => {
            let idx = guard.iter().position(|item| item.name == target)?;
            guard.remove(idx)
        }
        None => guard.pop_front(),
    }
}

fn build_tool_result_payload(
    call_id: &str,
    ok: bool,
    result: Value,
    name: Option<String>,
    telemetry: Option<ToolCallTelemetry>,
) -> Value {
    let mut payload = json!({
        "call_id": call_id,
        "ok": ok,
        "result": result,
    });
    if let Some(obj) = payload.as_object_mut() {
        let resolved_name = name.or_else(|| telemetry.as_ref().map(|t| t.name.clone()));
        if let Some(tool_name) = resolved_name {
            obj.insert("name".to_owned(), json!(tool_name));
        }
        if let Some(info) = telemetry {
            obj.insert("duration_ms".to_owned(), json!(info.duration_ms));
            obj.insert("mcp_started_at_ms".to_owned(), json!(info.mcp_started_at_ms));
            obj.insert("mcp_finished_at_ms".to_owned(), json!(info.mcp_finished_at_ms));
            if let Some(backend) = info.backend_used.filter(|b| !b.is_empty()) {
                obj.insert("backend_used".to_owned(), json!(backend));
            }
        }
    }
    payload
}

fn normalize_tool_result(ok: bool, raw: Value) -> Value {
    match raw {
        Value::Object(mut map) if map.contains_key("output") || map.contains_key("summary") => {
            map.entry("ok".to_owned()).or_insert(Value::Bool(ok));
            Value::Object(map)
        }
        Value::String(text) => json!({ "ok": ok, "output": text }),
        Value::Null => json!({ "ok": ok, "output": "" }),
        Value::Array(items) => {
            let texts: Vec<&str> = items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect();
            let output = if texts.is_empty() {
                Value::Array(items).to_string()
            } else {
                texts.join("\n")
            };
            json!({ "ok": ok, "output": output })
        }
        other => json!({ "ok": ok, "output": other.to_string() }),
    }
}

fn extract_text(body: &Value) -> &str {
    body.get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .or_else(|| body.get("text").and_then(Value::as_str))
        .unwrap_or_default()
}

pub(crate) async fn append_event<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<u64, HostError> {
    let req = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: kind.to_owned(),
        payload,
    };
    let event: SessionEvent = call_json(host, SESSION_SERVICE, "append_event", &req).await?;
    Ok(event.seq)
}
