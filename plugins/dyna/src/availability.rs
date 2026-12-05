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
use crate::redraw;
use crate::store::{self, NS_SESS, get_kv, get_meta, get_tree_for_room, sess_key};

pub(crate) const START_AVAILABILITY: &str = "start_availability";
pub(crate) const LIMIT_CLEARED_TOPIC: &str = "dyna.accounts.limit_cleared";

const WAIT_REDRAW_KIND: &str = "quota_wait";
const CLEARED_REDRAW_KIND: &str = "quota_cleared";
const MIN_RETRY_DELAY_MS: i64 = 1_000;
pub(crate) const STARTUP_RECHECK_DELAY_MS: i64 = 1_000;

#[derive(Serialize)]
struct StartAvailabilityRequest<'a> {
    provider_id: &'a str,
    model: &'a str,
    session_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_account_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_account_id: Option<&'a str>,
    continuing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded_account_id: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StartAvailability {
    NotDeferred,
    TimedQuota { retry_at_ms: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AvailabilityWait {
    pub provider_id: String,
    pub model: String,
    pub retry_at_ms: i64,
}

struct Wait<'a> {
    provider_id: &'a str,
    model: &'a str,
    retry_at_ms: i64,
    signal: u64,
}

enum Registration {
    Persisted,
    Stale,
    Stop,
}

pub(crate) async fn defer_start<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    profile_name: &str,
) -> Result<bool, HostError> {
    let profile_name = profile_name.trim();
    if profile_name.is_empty() {
        return Ok(false);
    }
    let Ok(model) = profile::resolve_profile(host, profile_name).await else {
        return Ok(false);
    };
    let Ok(selection) = crate::handoff_prepare::read_selection(host, session_id, &model).await
    else {
        return Ok(false);
    };
    for _ in 0..2 {
        let signal = state.availability_signal();
        let reply = probe(host, &selection, session_id).await;
        let Ok(Some(retry_at_ms)) = reply else {
            release(state, host, room_id, session_id).await?;
            return Ok(false);
        };
        let wait = Wait {
            provider_id: &selection.provider_id,
            model: &selection.model,
            retry_at_ms,
            signal,
        };
        match retain(state, host, (room_id, session_id), wait).await? {
            Registration::Persisted | Registration::Stop => return Ok(true),
            Registration::Stale => continue,
        }
    }
    release(state, host, room_id, session_id).await?;
    Ok(false)
}

async fn probe<H: Host + ?Sized>(
    host: &H,
    selection: &Selection,
    session_id: &str,
) -> Result<Option<i64>, HostError> {
    let request = StartAvailabilityRequest {
        provider_id: &selection.provider_id,
        model: &selection.model,
        session_id,
        previous_account_id: selection.previous_account_id.as_deref(),
        requested_account_id: selection.requested_account_id.as_deref(),
        continuing: selection.continuing,
        excluded_account_id: selection.excluded_account_id.as_deref(),
    };
    let reply: StartAvailability = call_json(
        host,
        dyna_accounts_contracts::ACCOUNTS_SERVICE,
        START_AVAILABILITY,
        &request,
    )
    .await?;
    Ok(match reply {
        StartAvailability::NotDeferred => None,
        StartAvailability::TimedQuota { retry_at_ms } => Some(retry_at_ms),
    })
}

async fn retain<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    wait: Wait<'_>,
) -> Result<Registration, HostError> {
    if !startable(host, room_id, session_id).await? {
        return Ok(Registration::Stop);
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
) -> Result<(), HostError> {
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if rt.value.availability_wait.take().is_none() {
        return Ok(());
    }
    rt.save(host).await?;
    drop(rt);
    cancel_retry(host, session_id).await;
    redraw::emit_ui_updated(host, CLEARED_REDRAW_KIND).await;
    Ok(())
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

pub(crate) async fn forget<H: Host + ?Sized>(host: &H, session_id: &str) {
    if let Ok(Some(mut rt)) =
        get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id)).await
        && rt.availability_wait.take().is_some()
    {
        let _ = store::put_kv(host, NS_SESS, &sess_key(session_id), &rt).await;
    }
    cancel_retry(host, session_id).await;
}
