use std::fmt::Write as _;

use dyna_accounts_contracts::{CLEAR_SESSION_AFFINITY, ClearSessionAffinityReq};
use nacho_contracts::agent::{ClearReq, ClearRes};
use nacho_contracts::session::{GetEventsReq, GetEventsRes, SessionEvent};
use nacho_kernel::{Context, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::manifest::{ACCOUNTS_SERVICE, LOOP_SERVICE, SESSION_SERVICE};
use crate::state::{PendingHandoff, PoolState};

pub const TOOL_RESULT_MAX_BYTES: usize = 2048;

#[derive(Debug, Deserialize)]
pub struct SessionIdReq {
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
pub struct PrepareHandoffReq {
    pub session_id: String,
    #[serde(default)]
    pub transcript_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PendingHandoffRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingHandoff>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PrepareHandoffRes {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_account_id: Option<String>,
    pub transcript: String,
    pub handoff_prompt: String,
}

pub fn handoff_prompt(path: &str) -> String {
    format!(
        "[Your account changed, so this is a new conversation: the earlier one is not in it. Read the end of {path} to see where you were. Your last turn stopped at a model call. Tool results longer than 2 KB are cut there; run the command again if you need its full output. Then continue the work. Your instructions and live context are current.]"
    )
}

pub(crate) async fn prepare_handoff(
    state: &PoolState,
    ctx: &Context,
    req: PrepareHandoffReq,
) -> Result<PrepareHandoffRes, KernelError> {
    let events = load_session_events(ctx, &req.session_id).await;
    let transcript = render_transcript(&events);
    let pending = state.take_handoff(&req.session_id);
    let provider_id = pending.as_ref().map(|p| p.provider_id.clone());
    let from_account_id = pending.as_ref().map(|p| p.from_account_id.clone());
    clear_session_state(ctx, &req.session_id, provider_id.clone()).await;
    let path = req
        .transcript_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("transcript.md");
    Ok(PrepareHandoffRes {
        session_id: req.session_id,
        provider_id,
        from_account_id,
        transcript,
        handoff_prompt: handoff_prompt(path),
    })
}

async fn clear_session_state(ctx: &Context, session_id: &str, provider_id: Option<String>) {
    let clear_req = ClearReq {
        session_id: session_id.to_owned(),
    };
    if let Ok(payload) = Payload::json(&clear_req) {
        let _ = ctx
            .call_service(LOOP_SERVICE, "clear", payload)
            .await
            .and_then(|out| out.parse_json::<ClearRes>());
    }
    let aff_req = ClearSessionAffinityReq {
        session_id: session_id.to_owned(),
        provider_id,
    };
    if let Ok(payload) = Payload::json(&aff_req) {
        let _ = ctx
            .call_service(ACCOUNTS_SERVICE, CLEAR_SESSION_AFFINITY, payload)
            .await;
    }
}

async fn load_session_events(ctx: &Context, session_id: &str) -> Vec<SessionEvent> {
    let req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq: 0,
        limit: None,
    };
    let Ok(payload) = Payload::json(&req) else {
        return Vec::new();
    };
    ctx.call_service(SESSION_SERVICE, "get_events", payload)
        .await
        .ok()
        .and_then(|out| out.parse_json::<GetEventsRes>().ok())
        .map(|res| res.events)
        .unwrap_or_default()
}

pub fn render_transcript(events: &[SessionEvent]) -> String {
    let mut out = String::new();
    for event in events {
        match event.kind.as_str() {
            "user_message" => append_text_section(&mut out, "User", &event.payload),
            "assistant_message" => append_text_section(&mut out, "Assistant", &event.payload),
            "tool_call" => append_tool_call(&mut out, &event.payload),
            "tool_result" => append_tool_result(&mut out, &event.payload),
            _ => {}
        }
    }
    out
}

fn append_text_section(out: &mut String, role: &str, payload: &Value) {
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let _ = writeln!(out, "## {role}\n\n{content}\n");
}

fn append_tool_call(out: &mut String, payload: &Value) {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let call_id = payload
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if call_id.is_empty() {
        let _ = writeln!(out, "### Tool Call: {name}\n");
    } else {
        let _ = writeln!(out, "### Tool Call: {name} ({call_id})\n");
    }
    let args = payload.get("arguments").filter(|v| !v.is_null());
    if let Some(args) = args
        && let Ok(rendered) = serde_json::to_string_pretty(args)
    {
        let _ = writeln!(out, "```json\n{rendered}\n```\n");
    } else if let Some(code) = payload
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "```\n{code}\n```\n");
    }
}

fn append_tool_result(out: &mut String, payload: &Value) {
    let call_id = payload
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if call_id.is_empty() {
        let _ = writeln!(out, "### Tool Result\n");
    } else {
        let _ = writeln!(out, "### Tool Result ({call_id})\n");
    }
    let raw = match payload.get("result") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        None => String::new(),
    };
    let (snippet, cut) = truncate_utf8(&raw, TOOL_RESULT_MAX_BYTES);
    if cut {
        let _ = writeln!(
            out,
            "{snippet}\n[truncated at 2 KB; run the command again if you need its full output]\n"
        );
    } else {
        let _ = writeln!(out, "{snippet}\n");
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}
