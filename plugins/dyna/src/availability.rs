use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, START_AVAILABILITY, StartAvailability, StartAvailabilityRequest,
};
use dyna_room::types::SessionState;
use nacho_contracts::services;
use nacho_contracts::timer::{CancelTimerReq, ScheduleTimerReq};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::handoff_admission::Selection;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{ID, TOPIC_ROOMS_AVAILABILITY, availability_timer_id};
use crate::models::SessionRuntime;
use crate::profile;
use crate::profile::TurnModel;
use crate::redraw;
use crate::store::{self, NS_SESS, get_kv, get_meta, get_tree_for_room, room_key, sess_key};

const WAIT_REDRAW_KIND: &str = "quota_wait";
const CLEARED_REDRAW_KIND: &str = "quota_cleared";
const MIN_RETRY_DELAY_MS: i64 = 1_000;
pub(crate) const STARTUP_RECHECK_DELAY_MS: i64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AvailabilityWait {
    pub provider_id: String,
    pub model: String,
    pub retry_at_ms: i64,
}

enum Registration {
    Persisted,
    Stale,
    Stop,
}

pub(crate) enum Startability {
    Ready {
        profile: String,
        model: Option<Box<TurnModel>>,
        signal: u64,
    },
    Deferred,
}

struct Probed {
    model: TurnModel,
    selection: Selection,
}

struct Wait<'a> {
    provider_id: &'a str,
    model: &'a str,
    retry_at_ms: i64,
    signal: u64,
}

pub(crate) async fn defer_start<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Startability, HostError> {
    let signal = state.availability_signal();
    let Some(profile) = snapshot_profile(state, host, room_id, session_id).await? else {
        let none = (signal, String::new(), None);
        return ready(state, host, room_id, session_id, none).await;
    };
    let Some(probed) = probed(host, session_id, &profile).await? else {
        return ready(state, host, room_id, session_id, (signal, profile, None)).await;
    };
    let reply = probe(host, &probed.selection, session_id).await;
    let Ok(Some(retry_at_ms)) = reply else {
        let model = Some(Box::new(probed.model));
        return ready(state, host, room_id, session_id, (signal, profile, model)).await;
    };
    let wait = Wait {
        provider_id: &probed.selection.provider_id,
        model: &probed.selection.model,
        retry_at_ms,
        signal,
    };
    match retain(state, host, (room_id, session_id), &profile, wait).await? {
        Registration::Persisted | Registration::Stop => Ok(Startability::Deferred),
        Registration::Stale => {
            requeue(host, room_id, session_id).await;
            Ok(Startability::Deferred)
        }
    }
}

pub(crate) async fn requeue<H: Host + ?Sized>(host: &H, room_id: &str, session_id: &str) {
    let at = host.now_ms() + STARTUP_RECHECK_DELAY_MS;
    schedule_retry(host, room_id, session_id, at).await;
}

async fn snapshot_profile<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let room = state.gate(&room_key(room_id)).hold_owned().await;
    let profile = session_profile(host, room_id, session_id).await?;
    drop(room);
    Ok(profile)
}

async fn ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    (signal, profile, model): (u64, String, Option<Box<TurnModel>>),
) -> Result<Startability, HostError> {
    if state.availability_signal() != signal {
        requeue(host, room_id, session_id).await;
        return Ok(Startability::Deferred);
    }
    release(state, host, room_id, session_id).await?;
    Ok(Startability::Ready {
        profile,
        model,
        signal,
    })
}

async fn probed<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    profile: &str,
) -> Result<Option<Probed>, HostError> {
    if profile.is_empty() {
        return Ok(None);
    }
    let Ok(model) = profile::resolve_profile(host, profile).await else {
        return Ok(None);
    };
    let Ok(selection) = crate::handoff_prepare::read_selection(host, session_id, &model).await
    else {
        return Ok(None);
    };
    Ok(Some(Probed { model, selection }))
}

async fn session_profile<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(None);
    };
    Ok(tree
        .sessions
        .get(session_id)
        .map(|sess| sess.profile.trim().to_owned()))
}

pub(crate) async fn invalidate<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) {
    if matches!(release(state, host, room_id, session_id).await, Ok(true)) {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
    }
}

async fn probe<H: Host + ?Sized>(
    host: &H,
    selection: &Selection,
    session_id: &str,
) -> Result<Option<i64>, HostError> {
    let request = StartAvailabilityRequest {
        provider_id: selection.provider_id.clone(),
        model: selection.model.clone(),
        session_id: session_id.to_owned(),
        previous_account_id: selection.previous_account_id.clone(),
        requested_account_id: selection.requested_account_id.clone(),
        continuing: selection.continuing,
        excluded_account_id: selection.excluded_account_id.clone(),
    };
    let reply: StartAvailability =
        call_json(host, ACCOUNTS_SERVICE, START_AVAILABILITY, &request).await?;
    Ok(match reply {
        StartAvailability::NotDeferred => None,
        StartAvailability::TimedQuota { retry_at_ms } => Some(retry_at_ms),
    })
}

async fn retain<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    profile: &str,
    wait: Wait<'_>,
) -> Result<Registration, HostError> {
    let room = state.gate(&room_key(room_id)).hold_owned().await;
    if !startable(host, room_id, session_id).await? {
        return Ok(Registration::Stop);
    }
    if session_profile(host, room_id, session_id).await?.as_deref() != Some(profile) {
        return Ok(Registration::Stale);
    }
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if rt.value.paused || rt.value.active_turn.is_some() {
        return Ok(Registration::Stop);
    }
    let retry_at_ms = wait.retry_at_ms.max(host.now_ms() + MIN_RETRY_DELAY_MS);
    let previous = rt.value.availability_wait.take();
    let changed = previous.as_ref().is_none_or(|previous| {
        previous.provider_id != wait.provider_id
            || previous.model != wait.model
            || previous.retry_at_ms != retry_at_ms
    });
    rt.value.availability_wait = Some(AvailabilityWait {
        provider_id: wait.provider_id.to_owned(),
        model: wait.model.to_owned(),
        retry_at_ms,
    });
    rt.save(host).await?;
    if state.availability_signal() != wait.signal {
        rt.value.availability_wait = None;
        rt.save(host).await?;
        return Ok(Registration::Stale);
    }
    drop(rt);
    drop(room);
    schedule_retry(host, room_id, session_id, retry_at_ms).await;
    if changed {
        redraw::emit_ui_updated(host, WAIT_REDRAW_KIND).await;
    }
    Ok(Registration::Persisted)
}

async fn startable<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(false);
    };
    if meta.paused {
        return Ok(false);
    }
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(false);
    };
    Ok(tree
        .sessions
        .get(session_id)
        .is_some_and(|sess| sess.state != SessionState::Closed))
}

async fn release<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if rt.value.availability_wait.take().is_none() {
        return Ok(false);
    }
    rt.save(host).await?;
    drop(rt);
    cancel_retry(host, session_id).await;
    redraw::emit_ui_updated(host, CLEARED_REDRAW_KIND).await;
    Ok(true)
}

pub(crate) async fn schedule_retry<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    retry_at_ms: i64,
) {
    let delay_ms = u64::try_from((retry_at_ms - host.now_ms()).max(1)).unwrap_or(1);
    let request = ScheduleTimerReq {
        timer_id: Some(availability_timer_id(session_id)),
        delay_ms,
        topic: TOPIC_ROOMS_AVAILABILITY.to_owned(),
        payload: json!({ "room_id": room_id, "session_id": session_id }),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &request).await;
}

pub(crate) async fn cancel_retry<H: Host + ?Sized>(host: &H, session_id: &str) {
    let request = CancelTimerReq {
        timer_id: availability_timer_id(session_id),
    };
    let _ = call_void(host, services::TIMER, "cancel", &request).await;
}

pub(crate) fn on_retry_timer<H: Host + ?Sized>(host: &H, payload: Value) {
    let Some(room_id) = payload.get("room_id").and_then(Value::as_str) else {
        return;
    };
    let Some(session_id) = payload.get("session_id").and_then(Value::as_str) else {
        return;
    };
    if !room_id.is_empty() && !session_id.is_empty() {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
    }
}

pub(crate) async fn on_limit_cleared<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    state.bump_availability_signal();
    wake_waiting(host).await;
}

pub(crate) async fn on_profile_changed<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    state.bump_availability_signal();
    wake_waiting(host).await;
}

async fn wake_waiting<H: Host + ?Sized>(host: &H) {
    for room_id in store::get_room_ids(host).await.unwrap_or_default() {
        let Some(meta) = get_meta(host, &room_id).await.ok().flatten() else {
            continue;
        };
        let Some(tree) = store::get_tree_for_wake_reconciliation(host, &meta)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        for sess in tree.sessions.values() {
            if sess.state == SessionState::Closed {
                continue;
            }
            let waiting = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(&sess.id))
                .await
                .ok()
                .flatten()
                .is_some_and(|rt| rt.availability_wait.is_some());
            if waiting {
                host.spawn_wake(room_id.clone(), sess.id.clone());
            }
        }
    }
}
