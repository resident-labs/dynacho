use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::session::AppendEventReq;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void};
use crate::manifest::SESSION_SERVICE;

#[derive(Debug, Default)]
pub(crate) struct TurnProjection {
    pub answer: String,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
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
        "tool_call_update" => project_tool_result(host, session_id, body).await,
        "usage_update" => {
            record_usage(body, state);
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) async fn finish_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    state: TurnProjection,
) -> Result<TurnRes, HostError> {
    let payload = json!({
        "answer": state.answer,
        "usage": {
            "input_tokens": state.input_tokens,
            "output_tokens": state.output_tokens,
        },
    });
    append_event(host, session_id, "agent.done", payload).await?;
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
    append_event(host, session_id, "agent.delta", json!({ "text": text })).await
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
    append_event(host, session_id, "agent.thinking", json!({ "text": text })).await
}

async fn project_tool_call<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
    state: &mut TurnProjection,
) -> Result<(), HostError> {
    state.steps = state.steps.saturating_add(1);
    let id = body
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
    append_event(
        host,
        session_id,
        "agent.tool_call",
        json!({ "id": id, "name": name, "arguments": arguments }),
    )
    .await
}

async fn project_tool_result<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    body: &Value,
) -> Result<(), HostError> {
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(status, "completed" | "failed") {
        return Ok(());
    }
    let id = body
        .get("toolCallId")
        .or_else(|| body.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let output = body
        .get("rawOutput")
        .or_else(|| body.get("content"))
        .cloned()
        .unwrap_or(Value::Null);
    append_event(
        host,
        session_id,
        "agent.tool_result",
        json!({ "id": id, "ok": status == "completed", "output": output }),
    )
    .await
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
