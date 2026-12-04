use dyna_accounts_contracts::AccountSwitchEvent;
use dyna_room::settle::settle_turn;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError};
use crate::models::{SessionRecord, SteerItem};
use crate::store::{NS_SESS, del_kv, get_kv, get_meta, get_tree_for_room, put_kv};
use crate::wake::{SettleCommit, SettleRequest, build_switch_settle_input, commit_settle};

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
    remember(host, &event.session_id, record).await
}

pub(crate) async fn remember<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    record: FreshSwitchRecord,
) -> Result<(), HostError> {
    put_kv(host, NS_SESS, &fresh_key(session_id), &record).await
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
        Ok(Some(commit)) => {
            let _ = clear_fresh(host, &req.session_id).await;
            Ok(Some(commit))
        }
        Ok(None) => Ok(None),
        Err(err) => {
            req.error = format!("Could not queue the continuation: {}", err.message);
            Ok(Some(commit_settle(state, host, req).await?))
        }
    }
}

pub(crate) async fn source<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<FreshSwitchRecord>, HostError> {
    let runtime = get_kv::<H, crate::models::SessionRuntime>(
        host,
        NS_SESS,
        &crate::store::sess_key(session_id),
    )
    .await?;
    Ok(runtime.and_then(|runtime| runtime.switch_source))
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
    if rt.value.switch_source.as_ref().is_some_and(|prior| {
        prior.provider_id == fresh.provider_id && prior.from_account_id == fresh.from_account_id
    }) {
        return Ok(None);
    }
    let active = rt.value.active_turn.take();
    let settle_in = build_switch_settle_input(host, &tree, &rt.value, active.as_ref(), req).await?;
    let out = settle_turn(&mut rt.value.open_deliveries, &settle_in);
    rt.value.replies_owed = out.next_owed.clone();
    rt.value.last_activity_ms = host.now_ms();
    rt.value.switch_source = Some(fresh);
    rt.value.queued_steers.insert(
        0,
        SteerItem {
            prompt: "Continue where you left off.".to_owned(),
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
