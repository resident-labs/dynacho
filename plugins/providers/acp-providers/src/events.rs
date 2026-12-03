use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void, kv_delete, kv_put};
use crate::manifest::SESSION_SERVICE;
use crate::mcp::ToolCallTelemetry;

pub(crate) const STREAM_NS: &str = "loop_stream";
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub(crate) struct TurnProjection {
    pub answer: String,
    pub segment_text: String,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_read_tokens: u64,
    pub call_names: HashMap<String, String>,
    pub call_started: HashMap<String, Instant>,
    pub mcp_telemetry: Option<Arc<Mutex<VecDeque<ToolCallTelemetry>>>>,
    pub last_stream_flush: Option<Instant>,
}

pub(crate) async fn append_user_message<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    content: &str,
    images: &[ImageAttachment],
) -> Result<(), HostError> {
    clear_stream(host, session_id).await;
    let payload = if images.is_empty() {
        json!({ "role": "user", "content": content })
    } else {
        json!({ "role": "user", "content": content, "images": images })
    };
    append_event(host, session_id, "user_message", payload).await?;
    emit_ui_updated(host, session_id).await;
    Ok(())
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
        "usage_update" => {
            record_usage(body, state);
            Ok(())
        }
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

pub(crate) async fn finish_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    state: TurnProjection,
) -> Result<TurnRes, HostError> {
    clear_stream(host, session_id).await;
    flush_partial_assistant(host, session_id, &state).await?;
    if state.input_tokens > 0 || state.output_tokens > 0 {
        append_event(
            host,
            session_id,
            "model_usage",
            json!({
                "turn_id": turn_id,
                "step": state.steps.max(1),
                "usage": {
                    "prompt_tokens": state.input_tokens,
                    "completion_tokens": state.output_tokens,
                    "cache_read": state.cached_read_tokens,
                },
            }),
        )
        .await?;
    }
    let done_payload = json!({
        "session_id": session_id,
        "turn_id": turn_id,
        "answer": &state.answer,
        "usage": {
            "input_tokens": state.input_tokens,
            "output_tokens": state.output_tokens,
        },
    });
    let _ = host.emit(topics::AGENT_DONE, done_payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(TurnRes {
        session_id: session_id.to_owned(),
        turn_id,
        step: state.steps.max(1),
        phase: LoopPhase::Completed {
            answer: state.answer,
        },
        steps_executed: state.steps,
    })
}

pub(crate) async fn finish_cancelled<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    state: TurnProjection,
) -> Result<TurnRes, HostError> {
    clear_stream(host, session_id).await;
    flush_partial_assistant(host, session_id, &state).await?;
    let payload = json!({
        "session_id": session_id,
        "turn_id": turn_id,
        "answer": "Stopped.",
    });
    append_event(host, session_id, "cancelled", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_CANCELLED, payload.clone()).await;
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(TurnRes {
        session_id: session_id.to_owned(),
        turn_id,
        step: state.steps.max(1),
        phase: LoopPhase::Completed {
            answer: "Stopped.".to_owned(),
        },
        steps_executed: state.steps,
    })
}

pub(crate) async fn record_turn_error<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    message: &str,
    append_error_event: bool,
) {
    clear_stream(host, session_id).await;
    if append_error_event {
        let _ = append_event(
            host,
            session_id,
            "error",
            json!({ "role": "system", "content": message }),
        )
        .await;
        let _ = host
            .emit(
                topics::AGENT_DONE,
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "error": message,
                }),
            )
            .await;
    }
    emit_ui_updated(host, session_id).await;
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
    state.answer.push_str(text);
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
    if !call_id.is_empty() {
        state.call_started.insert(call_id.to_owned(), Instant::now());
        if !name.is_empty() {
            state
                .call_names
                .insert(call_id.to_owned(), name.to_owned());
        }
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
    let name = state.call_names.remove(call_id).or_else(|| {
        body.get("title")
            .or_else(|| body.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let acp_ms = state
        .call_started
        .remove(call_id)
        .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    let telemetry = take_telemetry(state, name.as_deref());
    let payload = build_tool_result_payload(call_id, ok, result, name, (telemetry, acp_ms));
    append_event(host, session_id, "tool_result", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_RESULT, payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(())
}

fn bare_tool_name(name: &str) -> &str {
    let trimmed = name.trim();
    let without_verb = trimmed
        .strip_prefix("Run ")
        .or_else(|| trimmed.strip_prefix("run "))
        .map(str::trim)
        .unwrap_or(trimmed);
    without_verb
        .strip_prefix("mcp__sandbox__")
        .or_else(|| without_verb.strip_prefix("mcp_sandbox_"))
        .or_else(|| without_verb.strip_prefix("mcp_box_"))
        .or_else(|| without_verb.strip_prefix("sandbox_"))
        .or_else(|| without_verb.strip_prefix("sandbox:"))
        .or_else(|| without_verb.strip_prefix("sandbox/"))
        .unwrap_or(without_verb)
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
    timing_inputs: (Option<ToolCallTelemetry>, Option<u64>),
) -> Value {
    let (telemetry, acp_ms) = timing_inputs;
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
        if let Some(timing) = build_timing_object(telemetry.as_ref(), acp_ms) {
            obj.insert("timing".to_owned(), timing);
        }
        if let Some(info) = telemetry {
            obj.insert("duration_ms".to_owned(), json!(info.duration_ms));
            if let Some(backend) = info.backend_used.filter(|b| !b.is_empty()) {
                obj.insert("backend_used".to_owned(), json!(backend));
            }
        }
    }
    payload
}

fn build_timing_object(
    telemetry: Option<&ToolCallTelemetry>,
    acp_ms: Option<u64>,
) -> Option<Value> {
    let mut map = serde_json::Map::new();
    if let Some(ms) = acp_ms {
        map.insert("acp_ms".to_owned(), json!(ms));
    }
    if let Some(info) = telemetry {
        map.insert("mcp_setup_ms".to_owned(), json!(info.mcp_setup_ms));
        map.insert("backend_ms".to_owned(), json!(info.backend_ms));
        if info.started_at_ms > 0 {
            map.insert("started_at_ms".to_owned(), json!(info.started_at_ms));
        }
        if info.finished_at_ms > 0 {
            map.insert("finished_at_ms".to_owned(), json!(info.finished_at_ms));
        }
        if info.in_flight > 0 {
            map.insert("in_flight".to_owned(), json!(info.in_flight));
        }
        if let Some(target) = info.target.as_deref().filter(|t| !t.is_empty()) {
            map.insert("target".to_owned(), json!(target));
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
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

fn record_usage(body: &Value, state: &mut TurnProjection) {
    let input = body
        .get("inputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = body
        .get("cachedReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = body
        .get("outputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    state.input_tokens = state.input_tokens.saturating_add(input + cached);
    state.output_tokens = state.output_tokens.saturating_add(output);
    state.cached_read_tokens = state.cached_read_tokens.saturating_add(cached);
}

fn extract_text(body: &Value) -> &str {
    body.get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .or_else(|| body.get("text").and_then(Value::as_str))
        .unwrap_or_default()
}

async fn append_event<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<(), HostError> {
    let req = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: kind.to_owned(),
        payload,
    };
    call_void(host, SESSION_SERVICE, "append_event", &req).await
}
