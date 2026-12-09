use dyna_accounts_contracts::AccountSwitchEvent;
use dyna_room::settle::settle_turn;
use dyna_room::types::{DeliveryState, TurnCause};
use nacho_contracts::agent::LoopPhase;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::handoff_admission::checkpoint;
use crate::handoff_state;
use crate::host::{Host, HostError};
use crate::models::{SessionRecord, SessionRuntime, SteerItem};
use crate::store::{NS_SESS, del_kv, get_kv, get_meta, get_tree_for_room, put_kv, sess_key};
use crate::turn_settlement::PendingSettlement;
use crate::wake::{SettleCommit, SettleRequest, build_switch_settle_input};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FreshSwitchRecord {
    pub provider_id: String,
    pub from_account_id: String,
    #[serde(default)]
    pub room_turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Continuation {
    AccountChange { provider: String, from: String },
    NativeRecovery { provider: String, account: String },
}

impl Continuation {
    pub(crate) fn settled_on(&self, binding: &crate::handoff_state::BoundModel) -> bool {
        match self {
            Self::AccountChange { provider, from } => {
                binding.provider != *provider || binding.account != *from
            }
            Self::NativeRecovery { .. } => true,
        }
    }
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
    state: &RoomsState,
    host: &H,
    event: AccountSwitchEvent,
) -> Result<(), HostError> {
    let Some(loop_turn_id) = event.loop_turn_id else {
        return Ok(());
    };
    let key = sess_key(&event.session_id);
    let _held = state.gate(&key).hold_owned().await;
    let Some(active) = get_kv::<H, SessionRuntime>(host, NS_SESS, &key)
        .await?
        .and_then(|runtime| runtime.active_turn)
    else {
        return Ok(());
    };
    let Some(admitted) = handoff_state::read(host, &event.session_id)
        .await?
        .filter(|admitted| {
            admitted.room_turn_id == active.turn_id
                && admitted.loop_turn_id == loop_turn_id
                && admitted.binding.provider == event.provider_id
                && admitted.binding.account == event.from_account_id
        })
    else {
        return Ok(());
    };
    if !checkpoint(host, &event.session_id)
        .await?
        .is_some_and(|cp| {
            admitted.checkpoint_matches(&cp) && matches!(cp.phase, LoopPhase::Failed { .. })
        })
    {
        return Ok(());
    }
    remember(
        host,
        &event.session_id,
        FreshSwitchRecord {
            provider_id: event.provider_id,
            from_account_id: event.from_account_id,
            room_turn_id: Some(active.turn_id),
        },
    )
    .await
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
    req: &SettleRequest,
) -> Result<Option<SettleCommit>, HostError> {
    let event = get_kv::<H, FreshSwitchRecord>(host, NS_SESS, &fresh_key(&req.session_id))
        .await?
        .filter(|event| event.room_turn_id.as_deref() == Some(req.turn_id.as_str()));
    let reason = if let Some(event) = &event {
        Continuation::AccountChange {
            provider: event.provider_id.clone(),
            from: event.from_account_id.clone(),
        }
    } else if let Some(turn) = handoff_state::read(host, &req.session_id)
        .await?
        .filter(|turn| {
            turn.room_turn_id == req.turn_id
                && turn.delivery == crate::handoff_state::Delivery::NativeRefused
        })
    {
        Continuation::NativeRecovery {
            provider: turn.binding.provider,
            account: turn.binding.account,
        }
    } else {
        return Ok(None);
    };
    let commit = commit_switch(state, host, req, reason).await?;
    if event.is_some() {
        let _ = clear_fresh(host, &req.session_id).await;
    }
    Ok(commit)
}

pub(crate) async fn settle_continuation<H: Host + ?Sized>(
    host: &H,
    runtime: &mut crate::models::SessionRuntime,
    req: &SettleRequest,
) -> bool {
    if let Some(source) = &runtime.continuation
        && let Ok(Some(admitted)) = handoff_state::read(host, &req.session_id).await
        && admitted.room_turn_id == req.turn_id
        && admitted.delivery == crate::handoff_state::Delivery::Inline
        && source.settled_on(&admitted.binding)
    {
        let switched = matches!(source, Continuation::AccountChange { .. });
        runtime.continuation = None;
        return switched;
    }
    false
}

pub(crate) async fn append_switched_notice<H: Host + ?Sized>(
    host: &H,
    req: &SettleRequest,
    name: &str,
) {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let entry = crate::models::FeedEntry {
        id: format!("{}_account_switched", req.turn_id),
        seq: 0,
        from: dyna_room::types::Principal::Engine,
        surface: dyna_room::types::Surface::Engine,
        post: dyna_room::types::PostCreated {
            text: format!("{name} switched accounts."),
            home: dyna_room::types::Conversation::Feed,
            mentions: Vec::new(),
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    let _ = crate::store::append_post(host, &req.room_id, &entry).await;
}

pub(crate) async fn source<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<Continuation>, HostError> {
    let runtime = get_kv::<H, crate::models::SessionRuntime>(
        host,
        NS_SESS,
        &crate::store::sess_key(session_id),
    )
    .await?;
    Ok(runtime.and_then(|runtime| runtime.continuation))
}

async fn commit_switch<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &SettleRequest,
    reason: Continuation,
) -> Result<Option<SettleCommit>, HostError> {
    let meta = get_meta(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room not found"))?;
    let tree = get_tree_for_room(host, &meta)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    let mut rt = load_session(state, host, &req.room_id, &req.session_id).await?;
    if rt.value.continuation.as_ref() == Some(&reason) {
        return Ok(None);
    }
    let Some(mut active) = rt
        .value
        .active_turn
        .take()
        .filter(|active| active.turn_id == req.turn_id)
    else {
        return Ok(None);
    };
    let settle_in = build_switch_settle_input(host, &tree, &rt.value, Some(&active), req).await?;
    let retry_input = req.cause == TurnCause::InputUnsent
        && matches!(reason, Continuation::AccountChange { .. })
        && requeue_unsent(&mut rt.value, req, active.settlement.take());
    let out = settle_turn(&mut rt.value.open_deliveries, &settle_in);
    crate::wake::requeue_external_steers(host, &mut rt.value, &active, &req.session_id).await?;
    rt.value.replies_owed = out.next_owed.clone();
    rt.value.last_activity_ms = host.now_ms();
    rt.value.continuation = Some(reason);
    if !retry_input {
        rt.value
            .queued_steers
            .insert(0, SteerItem::plain("Continue where you left off.".to_owned()));
    }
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

fn requeue_unsent(
    rt: &mut SessionRuntime,
    req: &SettleRequest,
    pending: Option<PendingSettlement>,
) -> bool {
    let steers = pending.map_or_else(Vec::new, |pending| pending.retry_steers);
    let mut requeued = !steers.is_empty();
    rt.queued_steers.splice(..0, steers);
    for d in rt.open_deliveries.iter_mut().filter(|d| {
        d.to.session_id() == Some(req.session_id.as_str())
            && d.turn.as_deref() == Some(req.turn_id.as_str())
            && d.state == DeliveryState::Taken
    }) {
        d.state = DeliveryState::Pending;
        d.turn = None;
        d.wake = true;
        d.steered = false;
        requeued = true;
    }
    requeued
}
