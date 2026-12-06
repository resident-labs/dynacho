use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nacho_contracts::session::{AppendEventReq, SessionEvent};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, kv_delete, kv_put};
use crate::manifest::SESSION_SERVICE;
use crate::tool_telemetry::{Invocation, ToolCallTelemetry, ToolTelemetry};
use crate::vendor::AcpVendor;

pub(crate) const STREAM_NS: &str = "loop_stream";
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

struct ObservedToolCall {
    name: String,
    invocation: Option<Invocation>,
}

#[derive(Default)]
pub(crate) struct TurnProjection {
    pub segment_text: String,
    pub steps: u32,
    pub prompt_accepted: bool,
    calls: HashMap<String, ObservedToolCall>,
    mcp: Option<(Arc<ToolTelemetry>, Arc<dyn AcpVendor>)>,
    last_stream_flush: Option<Instant>,
}

impl TurnProjection {
    pub(crate) fn with_mcp(
        telemetry: Option<Arc<ToolTelemetry>>,
        vendor: Arc<dyn AcpVendor>,
    ) -> Self {
        Self {
            mcp: telemetry.map(|telemetry| (telemetry, vendor)),
            ..Self::default()
        }
    }

    fn remember_tool_call(&mut self, call_id: &str, name: &str, body: &Value, arguments: &Value) {
        let invocation =
            self.mcp.as_ref().and_then(|(telemetry, vendor)| {
                let name = body.get("name").and_then(Value::as_str).unwrap_or(name);
                let name = sandbox_tool_name(name)?;
                if !arguments.is_object() {
                    return None;
                }
                let invocation = Invocation {
                    name: name.to_owned(),
                    arguments: vendor.strip_tool_args(arguments.clone()),
                };
                if self.calls.iter().any(|(id, call)| {
                    id != call_id && call.invocation.as_ref() == Some(&invocation)
                }) {
                    telemetry.disqualify(invocation.clone());
                }
                Some(invocation)
            });
        if let Some(existing) = self.calls.get_mut(call_id) {
            if existing.invocation != invocation {
                if let Some((telemetry, _)) = self.mcp.as_ref() {
                    if let Some(prev) = existing.invocation.take() {
                        telemetry.disqualify(prev);
                    }
                    if let Some(next) = invocation {
                        telemetry.disqualify(next);
                    }
                } else {
                    existing.invocation = None;
                }
            }
            return;
        }
        self.calls.insert(
            call_id.to_owned(),
            ObservedToolCall {
                name: name.to_owned(),
                invocation,
            },
        );
    }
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
    state.prompt_accepted = true;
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
    let arguments = body
        .get("rawInput")
        .or_else(|| body.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    if !call_id.is_empty() && !name.is_empty() {
        state.prompt_accepted = true;
        state.remember_tool_call(call_id, name, body, &arguments);
    }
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
    let ok = status == "completed";
    let call = state.calls.remove(call_id);
    state.prompt_accepted |= call.is_some();
    let name = call.as_ref().map(|call| call.name.clone()).or_else(|| {
        body.get("title")
            .or_else(|| body.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let telemetry = call.and_then(|call| {
        let (telemetry, _) = state.mcp.as_ref()?;
        telemetry.take(call.invocation?, ok)
    });
    let vendor_output = ["rawOutput", "content"]
        .into_iter()
        .filter_map(|key| body.get(key))
        .find(|value| !empty_output(value));
    let result = if let Some(raw) = vendor_output {
        normalize_tool_result(ok, raw.clone())
    } else {
        let output = telemetry.as_ref().and_then(|info| info.output.as_deref());
        json!({ "ok": ok, "output": output.unwrap_or_default() })
    };
    let payload = build_tool_result_payload(call_id, ok, result, name, telemetry);
    append_event(host, session_id, "tool_result", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_RESULT, payload).await;
    emit_ui_updated(host, session_id).await;
    Ok(())
}

fn empty_output(value: &Value) -> bool {
    let inner = unwrap_acp_content(value);
    match inner {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty() || items.iter().all(is_vendor_image_value),
        Value::Object(fields) => {
            if fields.is_empty() || is_vendor_image_object(fields) {
                return true;
            }
            if !fields.contains_key("output")
                && !fields.contains_key("summary")
                && let Some(items) = fields.get("content").and_then(Value::as_array)
            {
                return items.is_empty() || items.iter().all(is_vendor_image_value);
            }
            false
        }
        _ => false,
    }
}

fn sandbox_tool_name(name: &str) -> Option<&str> {
    let name = name.strip_prefix("Run ").unwrap_or(name);
    name.strip_prefix("mcp__sandbox__")
        .or_else(|| name.strip_prefix("mcp_sandbox_"))
        .or_else(|| name.strip_prefix("sandbox/"))
        .filter(|name| !name.is_empty())
}

fn build_tool_result_payload(
    call_id: &str,
    ok: bool,
    mut result: Value,
    name: Option<String>,
    telemetry: Option<ToolCallTelemetry>,
) -> Value {
    if let Some(info) = telemetry.as_ref()
        && !info.images.is_empty()
        && let Ok(encoded_images) = serde_json::to_value(&info.images)
        && let Some(obj) = result.as_object_mut()
    {
        obj.insert("images".to_owned(), encoded_images);
    }
    let mut payload = json!({
        "call_id": call_id,
        "ok": ok,
        "result": result,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(tool_name) = name {
            obj.insert("name".to_owned(), json!(tool_name));
        }
        if let Some(info) = telemetry {
            obj.insert("duration_ms".to_owned(), json!(info.duration_ms));
            obj.insert(
                "mcp_started_at_ms".to_owned(),
                json!(info.mcp_started_at_ms),
            );
            obj.insert(
                "mcp_finished_at_ms".to_owned(),
                json!(info.mcp_finished_at_ms),
            );
            if let Some(backend) = info.backend_used.filter(|b| !b.is_empty()) {
                obj.insert("backend_used".to_owned(), json!(backend));
            }
            if let Some(run_id) = info.run_id.filter(|id| !id.trim().is_empty()) {
                obj.insert("run_id".to_owned(), json!(run_id));
            }
        }
    }
    payload
}

fn normalize_tool_result(ok: bool, raw: Value) -> Value {
    let raw = unwrap_acp_content(&raw).clone();
    match raw {
        Value::Object(mut map) if map.contains_key("output") || map.contains_key("summary") => {
            map.remove("backend_used");
            map.remove("run_id");
            map.remove("images");
            strip_nested_vendor_media(&mut map);
            map.entry("ok".to_owned()).or_insert(Value::Bool(ok));
            Value::Object(map)
        }
        Value::Object(ref map) if is_vendor_image_object(map) => {
            json!({ "ok": ok, "output": "" })
        }
        Value::Object(mut map) if map.get("content").is_some_and(Value::is_array) => {
            let items = map
                .remove("content")
                .and_then(|val| val.as_array().cloned())
                .unwrap_or_default();
            normalize_array_result(ok, items)
        }
        Value::Object(ref map)
            if map.get("type").and_then(Value::as_str) == Some("text")
                && map.get("text").and_then(Value::as_str).is_some() =>
        {
            let text = map.get("text").and_then(Value::as_str).unwrap_or_default();
            json!({ "ok": ok, "output": text })
        }
        Value::String(text) => json!({ "ok": ok, "output": text }),
        Value::Null => json!({ "ok": ok, "output": "" }),
        Value::Array(items) => normalize_array_result(ok, items),
        other => json!({ "ok": ok, "output": other.to_string() }),
    }
}

fn strip_nested_vendor_media(map: &mut serde_json::Map<String, Value>) {
    let keys: Vec<String> = map.keys().cloned().collect();
    for key in keys {
        if key == "ok" {
            continue;
        }
        let Some(val) = map.get_mut(&key) else {
            continue;
        };
        if is_vendor_image_value(val) {
            map.remove(&key);
            continue;
        }
        if let Value::Array(items) = val
            && items.iter().any(is_vendor_image_value)
        {
            items.retain(|item| !is_vendor_image_value(item));
            if items.is_empty() {
                map.remove(&key);
            }
        } else if let Value::Object(inner) = val {
            strip_nested_vendor_media(inner);
            if inner.is_empty() {
                map.remove(&key);
            }
        }
    }
}

fn normalize_array_result(ok: bool, items: Vec<Value>) -> Value {
    let mut texts = Vec::new();
    let mut non_image = Vec::new();
    let mut saw_image = false;
    let mut has_non_text = false;
    let mut has_top_level_text = false;
    for item in items {
        if item.get("text").and_then(Value::as_str).is_some() {
            has_top_level_text = true;
        }
        let inner = unwrap_acp_content(&item);
        if is_vendor_image_value(inner) {
            saw_image = true;
            continue;
        }
        if let Some(text) = inner.get("text").and_then(Value::as_str) {
            texts.push(text.to_owned());
        } else {
            has_non_text = true;
        }
        non_image.push(item);
    }
    let output = if !texts.is_empty() && (saw_image || !has_non_text || has_top_level_text) {
        texts.join("\n")
    } else if non_image.is_empty() {
        String::new()
    } else {
        Value::Array(non_image).to_string()
    };
    json!({ "ok": ok, "output": output })
}

fn unwrap_acp_content(value: &Value) -> &Value {
    let mut cur = value;
    for _ in 0..4 {
        let Some(map) = cur.as_object() else {
            break;
        };
        if map.get("type").and_then(Value::as_str) == Some("content")
            && let Some(inner) = map.get("content")
            && inner.is_object()
        {
            cur = inner;
        } else {
            break;
        }
    }
    cur
}

fn is_vendor_image_value(value: &Value) -> bool {
    unwrap_acp_content(value)
        .as_object()
        .is_some_and(is_vendor_image_object)
}

fn is_vendor_image_object(map: &serde_json::Map<String, Value>) -> bool {
    if map.get("type").and_then(Value::as_str) == Some("content")
        && let Some(inner) = map.get("content").and_then(Value::as_object)
    {
        return is_vendor_image_object(inner);
    }
    let kind = map.get("type").and_then(Value::as_str).unwrap_or_default();
    if matches!(kind, "image" | "image_url" | "input_image") {
        return true;
    }
    if map.contains_key("image_url") || map.contains_key("data_base64") {
        return true;
    }
    if map
        .get("source")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
        == Some("base64")
    {
        return true;
    }
    map.contains_key("data") && (map.contains_key("mimeType") || map.contains_key("mime_type"))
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
