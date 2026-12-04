use std::fmt::Write as _;

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountSwitchEvent, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes,
    RESET_ACCOUNT_CONVERSATION, ResetAccountConversationReq,
};
use dyna_room::settle::settle_turn;
use dyna_room::time::civil_from_days;
use nacho_contracts::agent::{ClearReq, ClearRes};
use nacho_contracts::projects::{GetSessionProjectReq, LocalFsWriteReq, SessionProjectRes};
use nacho_contracts::services;
use nacho_contracts::session::{AppendEventReq, GetEventsReq, GetEventsRes, SessionEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError, call_json, call_void};
use crate::models::{SessionRecord, SteerItem};
use crate::store::{NS_SESS, del_kv, get_kv, get_meta, get_tree_for_room, put_kv};
use crate::wake::{SettleCommit, SettleRequest, build_switch_settle_input, commit_settle};

pub(crate) const TOOL_RESULT_MAX_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FreshSwitchRecord {
    pub provider_id: String,
    pub from_account_id: String,
    pub at: i64,
}

#[derive(Debug, Deserialize)]
struct SessionClosedEvent {
    #[serde(default)]
    closed: Vec<String>,
}

pub(crate) fn fresh_key(session_id: &str) -> String {
    format!("fresh/{session_id}")
}

pub(crate) async fn on_account_switch<H: Host + ?Sized>(
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let event: AccountSwitchEvent = serde_json::from_value(data)
        .map_err(|err| HostError::new("invalid_event", err.to_string()))?;
    if event.session_id.trim().is_empty() {
        return Ok(());
    }
    let record = FreshSwitchRecord {
        provider_id: event.provider_id,
        from_account_id: event.from_account_id,
        at: host.now_ms(),
    };
    put_kv(host, NS_SESS, &fresh_key(&event.session_id), &record).await
}

pub(crate) async fn on_session_closed<H: Host + ?Sized>(
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let event: SessionClosedEvent = serde_json::from_value(data)
        .map_err(|err| HostError::new("invalid_event", err.to_string()))?;
    for session_id in event.closed {
        let _ = clear_fresh(host, &session_id).await;
    }
    Ok(())
}

pub(crate) async fn clear_fresh<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    del_kv(host, NS_SESS, &fresh_key(session_id)).await
}

pub(crate) async fn settle_failed_switch<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &mut SettleRequest,
) -> Result<Option<SettleCommit>, HostError> {
    match commit_switch(state, host, req).await {
        Ok(Some(mut commit)) => {
            if let Err(err) = clear_fresh(host, &req.session_id).await {
                req.error = format!(
                    "Conversation reset, but could not finish the account switch: {}",
                    err.message
                );
                commit.targets.clear();
                let event = AppendEventReq {
                    session_id: req.session_id.clone(),
                    kind: "error".to_owned(),
                    payload: json!({"role": "system", "content": req.error}),
                };
                let _ = call_void(host, services::SESSION, "append_event", &event).await;
            }
            Ok(Some(commit))
        }
        Ok(None) => Ok(None),
        Err(err) => {
            let _ = clear_fresh(host, &req.session_id).await;
            req.error = format!("Could not switch accounts: {}", err.message);
            let mut commit = commit_settle(state, host, req).await?;
            commit.targets.retain(|target| target != &req.session_id);
            Ok(Some(commit))
        }
    }
}

async fn commit_switch<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &SettleRequest,
) -> Result<Option<SettleCommit>, HostError> {
    let Some(fresh) =
        get_kv::<H, FreshSwitchRecord>(host, NS_SESS, &fresh_key(&req.session_id)).await?
    else {
        return Ok(None);
    };
    let meta = get_meta(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room not found"))?;
    let tree = get_tree_for_room(host, &meta)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    let mut rt = load_session(state, host, &req.room_id, &req.session_id).await?;
    let active = rt.value.active_turn.take();
    let settle_in = build_switch_settle_input(host, &tree, &rt.value, active.as_ref(), req).await?;
    let out = settle_turn(&mut rt.value.open_deliveries, &settle_in);
    rt.value.replies_owed = out.next_owed.clone();
    rt.value.last_activity_ms = host.now_ms();
    let path = export_transcript(host, &req.session_id).await?;
    clear_conversation(host, &req.session_id, fresh).await?;
    rt.value.queued_steers.insert(
        0,
        SteerItem {
            prompt: handoff_prompt(&path),
            images: Vec::new(),
            attachments: Vec::new(),
        },
    );
    let paused_self = rt.value.paused;
    rt.save(host).await?;
    drop(rt);
    let has_handler = tree
        .sessions
        .get(&req.session_id)
        .is_some_and(SessionRecord::has_handler);
    let targets = if !paused_self && !has_handler {
        vec![req.session_id.clone()]
    } else {
        Vec::new()
    };
    let parent = tree
        .sessions
        .get(&req.session_id)
        .and_then(|s| s.parent.clone());
    Ok(Some(SettleCommit {
        out,
        paused: meta.paused,
        targets,
        parent,
    }))
}

pub(crate) fn handoff_prompt(path: &str) -> String {
    format!(
        "[Your account changed, so this is a new conversation: the earlier one is not in it. Read the end of {path} to see where you were. Your last turn stopped at a model call. Tool results longer than 2 KB are cut there; run the command again if you need its full output. Then continue the work. Your instructions and live context are current.]"
    )
}

async fn export_transcript<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<String, HostError> {
    let events = load_session_events(host, session_id).await?;
    let markdown = render_transcript(&events);
    let stamp = utc_stamp(host.now_ms());
    let local_path = format!(".dyna/transcripts/{stamp}.md");
    write_local_transcript(host, session_id, &local_path, markdown).await?;
    Ok(local_path)
}

async fn write_local_transcript<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    path: &str,
    content: String,
) -> Result<(), HostError> {
    let root = session_project_root(host, session_id)
        .await?
        .unwrap_or_else(|| ".".to_owned());
    let req = LocalFsWriteReq {
        root,
        path: path.to_owned(),
        content,
    };
    call_void(host, services::FS_LOCAL, "write", &req).await
}

async fn session_project_root<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
    };
    let res: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &req).await?;
    Ok(res.project.map(|p| p.root_path))
}

async fn clear_conversation<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    fresh: FreshSwitchRecord,
) -> Result<(), HostError> {
    let registry: ListAccountProvidersRes =
        call_json(host, ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS, &Value::Null).await?;
    let provider = registry
        .providers
        .into_iter()
        .find(|provider| provider.id == fresh.provider_id)
        .ok_or_else(|| {
            HostError::new(
                "provider_not_found",
                format!(
                    "Outgoing provider '{}' is no longer registered",
                    fresh.provider_id
                ),
            )
        })?;
    let req = ClearReq {
        session_id: session_id.to_owned(),
    };
    call_json::<_, _, ClearRes>(host, services::LOOP, "clear", &req).await?;
    if provider.runtime_id.is_some() {
        let req = ResetAccountConversationReq {
            session_id: req.session_id,
            provider_id: fresh.provider_id,
            account_id: fresh.from_account_id,
        };
        call_void(host, &provider.service, RESET_ACCOUNT_CONVERSATION, &req).await?;
    }
    Ok(())
}

async fn load_session_events<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Vec<SessionEvent>, HostError> {
    let req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq: 0,
        limit: None,
    };
    call_json::<_, _, GetEventsRes>(host, services::SESSION, "get_events", &req)
        .await
        .map(|res| res.events)
}

pub(crate) fn render_transcript(events: &[SessionEvent]) -> String {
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
    let raw = format_tool_result(payload);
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

fn format_tool_result(payload: &Value) -> String {
    match payload.get("result") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        None => String::new(),
    }
}

pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn utc_stamp(at_ms: i64) -> String {
    let secs = at_ms.div_euclid(1_000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400);
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}
