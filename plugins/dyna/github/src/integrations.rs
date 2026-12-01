use std::collections::BTreeMap;

use dyna_github_core::{TrackedIssue, TrackedPr};
use dyna_session_contracts::{DeliverReq, METHOD_DELIVER, SESSION_INBOX};
use nacho_contracts::services;
#[cfg(feature = "native")]
use nacho_contracts::timer::CancelOwnerTimersReq;
use nacho_contracts::timer::ScheduleTimerReq;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void, decode};
use crate::manifest::{
    ID, KEY_ISSUES, KEY_PRS, RESPONSIBILITIES_SERVICE, TICK_TIMER_ID, TOPIC_TICK, item_key,
};
use crate::store::{PollEffect, modify};

#[derive(Debug, Clone, Deserialize)]
struct TransferredHold {
    id: String,
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TransferredEvent {
    from_session_id: String,
    to_session_id: String,
    #[serde(default)]
    holds: Vec<TransferredHold>,
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(host: &H, delay_ms: u64) {
    let req = ScheduleTimerReq {
        timer_id: Some(TICK_TIMER_ID.to_owned()),
        delay_ms,
        topic: TOPIC_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

#[cfg(feature = "native")]
pub(crate) async fn cancel_timers<H: Host + ?Sized>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) async fn hold_pr<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    repo: &str,
    number: i64,
    url: &str,
) -> Result<(), HostError> {
    let id = item_key(repo, number);
    let req = json!({
        "plugin_id": ID,
        "session_id": session_id,
        "kind": "pr",
        "id": id,
        "label": format!("PR {id}"),
        "metadata": { "repo": repo, "number": number, "url": url }
    });
    call_void(host, RESPONSIBILITIES_SERVICE, "hold", &req).await
}

pub(crate) async fn hold_issue<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    repo: &str,
    number: i64,
    url: &str,
) -> Result<(), HostError> {
    let id = item_key(repo, number);
    let req = json!({
        "plugin_id": ID,
        "session_id": session_id,
        "kind": "issue",
        "id": id,
        "label": format!("Issue {id}"),
        "metadata": { "repo": repo, "number": number, "url": url }
    });
    call_void(host, RESPONSIBILITIES_SERVICE, "hold", &req).await
}

pub(crate) async fn progress_hold<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    repo: &str,
    number: i64,
) {
    let req = json!({
        "session_id": session_id,
        "kind": kind,
        "id": item_key(repo, number),
    });
    let _ = call_void(host, RESPONSIBILITIES_SERVICE, "progress", &req).await;
}

pub(crate) async fn release_hold<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    repo: &str,
    number: i64,
) {
    let req = json!({
        "session_id": session_id,
        "kind": kind,
        "id": item_key(repo, number),
    });
    let _ = call_void(host, RESPONSIBILITIES_SERVICE, "release", &req).await;
}

pub(crate) async fn post_notice<H: Host + ?Sized>(
    host: &H,
    _room_id: &str,
    target_session_id: &str,
    text: &str,
) {
    let req = DeliverReq {
        session_id: target_session_id.to_owned(),
        text: text.to_owned(),
        kind: "github".to_owned(),
        wake: true,
        immediate: false,
        dedupe_key: None,
        attachments: Vec::new(),
    };
    let _ = call_void(host, SESSION_INBOX, METHOD_DELIVER, &req).await;
}

pub(crate) async fn flush_effects<H: Host + ?Sized>(host: &H, effects: Vec<PollEffect>) {
    for effect in effects {
        match effect {
            PollEffect::ProgressHold {
                session_id,
                kind,
                repo,
                number,
            } => {
                progress_hold(host, &session_id, &kind, &repo, number).await;
            }
            PollEffect::ReleaseHold {
                session_id,
                kind,
                repo,
                number,
            } => {
                release_hold(host, &session_id, &kind, &repo, number).await;
            }
            PollEffect::Notice {
                room_id,
                target_session_id,
                text,
            } => {
                post_notice(host, &room_id, &target_session_id, &text).await;
            }
        }
    }
}

pub(crate) async fn handle_transferred<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<(), HostError> {
    let event: TransferredEvent = decode(payload)?;
    let pr_ids: Vec<String> = event
        .holds
        .iter()
        .filter(|h| h.kind == "pr")
        .map(|h| h.id.clone())
        .collect();
    let issue_ids: Vec<String> = event
        .holds
        .iter()
        .filter(|h| h.kind == "issue")
        .map(|h| h.id.clone())
        .collect();
    if !pr_ids.is_empty() {
        transfer_prs(host, &event.from_session_id, &event.to_session_id, &pr_ids).await?;
    }
    if !issue_ids.is_empty() {
        transfer_issues(
            host,
            &event.from_session_id,
            &event.to_session_id,
            &issue_ids,
        )
        .await?;
    }
    Ok(())
}

async fn transfer_prs<H: Host + ?Sized>(
    host: &H,
    from_session_id: &str,
    to_session_id: &str,
    ids: &[String],
) -> Result<(), HostError> {
    modify(host, KEY_PRS, |prs: &mut BTreeMap<String, TrackedPr>| {
        for id in ids {
            if let Some(row) = prs.get_mut(id)
                && row.session_id == from_session_id
            {
                row.session_id = to_session_id.to_owned();
            }
        }
        Ok(())
    })
    .await
}

async fn transfer_issues<H: Host + ?Sized>(
    host: &H,
    from_session_id: &str,
    to_session_id: &str,
    ids: &[String],
) -> Result<(), HostError> {
    modify(host, KEY_ISSUES, |issues: &mut BTreeMap<String, TrackedIssue>| {
        for id in ids {
            if let Some(row) = issues.get_mut(id)
                && row.session_id == from_session_id
            {
                row.session_id = to_session_id.to_owned();
            }
        }
        Ok(())
    })
    .await
}
