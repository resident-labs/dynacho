use std::collections::BTreeMap;

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, START_AVAILABILITY, StartAvailability};
use dyna_room::api::SessionDeferred;
use dyna_room::types::SessionState;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};

use crate::api::RoomsState;
use crate::fold::{load_session, standing};
use crate::host::{Host, HostError, call_json, decode};
use crate::models::{RoomMeta, RoomTree, SessionRuntime};
use crate::profile::{self, TurnModel};
use crate::session_meta::StoredSessionRecord;
use crate::store::{self, room_key};
use crate::waiting::has_pending_wake;

const PREFIX: &str = "quota_wait/";

pub(crate) fn work_namespace(room_id: &str) -> String {
    format!("dyna_rooms_work_{room_id}")
}

pub(crate) async fn get<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<SessionDeferred>, HostError> {
    store::get_kv(
        host,
        &work_namespace(room_id),
        &format!("{PREFIX}{session_id}"),
    )
    .await
}

pub(crate) async fn clear<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    store::del_kv(
        host,
        &work_namespace(room_id),
        &format!("{PREFIX}{session_id}"),
    )
    .await
}

pub(crate) async fn list<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<BTreeMap<String, SessionDeferred>, HostError> {
    let req = KvListReq {
        namespace: work_namespace(room_id),
        prefix: PREFIX.to_owned(),
    };
    let listed: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    listed
        .entries
        .into_iter()
        .filter_map(|entry| {
            let id = entry.key.strip_prefix(PREFIX)?;
            Some(decode(entry.value).map(|wait| (id.to_owned(), wait)))
        })
        .collect()
}

pub(crate) async fn update<H: Host + ?Sized>(
    host: &H,
    (room_id, session_id): (&str, &str),
    previous: Option<&SessionDeferred>,
    next: Option<&SessionDeferred>,
) -> Result<bool, HostError> {
    if previous == next {
        return Ok(false);
    }
    if let Some(next) = next {
        let ns = work_namespace(room_id);
        store::put_kv(host, &ns, &format!("{PREFIX}{session_id}"), next).await?;
    } else {
        clear(host, room_id, session_id).await?;
    }
    Ok(true)
}

pub(crate) enum Admission {
    Ready(Result<Box<TurnModel>, HostError>),
    Wait(SessionDeferred),
}

pub(crate) async fn probe<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    profile: &str,
) -> Admission {
    let model = if profile.trim().is_empty() {
        Err(profile::no_profile(session_id))
    } else {
        profile::resolve_profile(host, profile.trim()).await
    };
    let model = match model {
        Ok(model) => model,
        Err(error) => return Admission::Ready(Err(error)),
    };
    if model.api_binding.is_none() && model.runtime_id.is_none() {
        return Admission::Ready(Ok(Box::new(model)));
    }
    if let Ok(request) = crate::handoff_prepare::read_selection(host, session_id, &model).await
        && let Ok(StartAvailability::Wait { provider_name, retry_at_ms }) =
            call_json(host, ACCOUNTS_SERVICE, START_AVAILABILITY, &request).await
    {
        return Admission::Wait(SessionDeferred {
            provider_id: request.provider_id,
            provider_name,
            retry_at_ms,
        });
    }
    Admission::Ready(Ok(Box::new(model)))
}

pub(crate) fn fresh(rt: &SessionRuntime) -> bool {
    !rt.paused && rt.active_turn.is_none() && has_pending_wake(rt)
}

pub(crate) fn open_profile(rec: &StoredSessionRecord) -> Option<&str> {
    (rec.state != SessionState::Closed && rec.handler_service.as_deref().is_none_or(str::is_empty))
        .then_some(rec.profile.as_str())
}

pub(crate) async fn recheck_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room: &RoomMeta,
    tree: &RoomTree,
) -> Result<BTreeMap<String, SessionDeferred>, HostError> {
    let waits = list(host, &room.id).await?;
    if !room.paused {
        for (id, previous) in &waits {
            if let Some(rec) = tree.sessions.get(id)
                && rec.state != SessionState::Closed
                && !rec.has_handler()
            {
                let _ = recheck_one(state, host, (&room.id, id), previous, &rec.profile).await;
            }
        }
    }
    Ok(waits)
}

async fn recheck_one<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, id): (&str, &str),
    previous: &SessionDeferred,
    profile: &str,
) -> Result<(), HostError> {
    let Some(_executor) = state.gate(&crate::wake::executor_key(id)).try_hold_owned() else {
        return Ok(());
    };
    let current = standing(host, id).await?;
    if current.paused || current.busy || get(host, room_id, id).await?.as_ref() != Some(previous) {
        return Ok(());
    }
    let next = match probe(host, id, profile).await {
        Admission::Wait(wait) => Some(wait),
        Admission::Ready(_) => None,
    };
    let changed = {
        let _room = state.gate(&room_key(room_id)).hold_owned().await;
        if !still_open(host, room_id, id, profile).await? {
            return Ok(());
        }
        let rt = load_session(state, host, room_id, id).await?;
        if !fresh(&rt.value) || get(host, room_id, id).await?.as_ref() != Some(previous) {
            return Ok(());
        }
        update(host, (room_id, id), Some(previous), next.as_ref()).await?
    };
    if changed {
        if next.is_none() {
            host.spawn_wake(room_id.to_owned(), id.to_owned());
        }
        redraw(host, next.is_some()).await;
    }
    Ok(())
}

async fn still_open<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    profile: &str,
) -> Result<bool, HostError> {
    if store::get_meta(host, room_id)
        .await?
        .is_none_or(|room| room.paused)
    {
        return Ok(false);
    }
    let tree = store::get_stored_tree(host, room_id).await?;
    Ok(tree
        .as_ref()
        .and_then(|tree| tree.sessions.get(session_id))
        .and_then(open_profile)
        == Some(profile))
}

pub(crate) async fn redraw<H: Host + ?Sized>(host: &H, waiting: bool) {
    crate::redraw::emit_ui_updated(
        host,
        if waiting {
            "quota_wait"
        } else {
            "quota_cleared"
        },
    )
    .await;
}
