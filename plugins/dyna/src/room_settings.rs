pub(crate) use dyna_room::api::SetPausedReq;
use dyna_room::types::SessionState;
use serde::Deserialize;
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::manifest::TOPIC_ROOM_PAUSED;
use crate::models::RoomMeta;
use crate::ops;
use crate::redraw;
use crate::store::{self, NS_META, room_key};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UpdateRoomReq {
    pub room_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub approval_required: Option<bool>,
}

pub(crate) async fn update_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UpdateRoomReq,
) -> Result<RoomMeta, HostError> {
    let name = req.name.as_deref().map(str::trim);
    if name == Some("") {
        return Err(HostError::new("invalid_name", "a room needs a name"));
    }
    let meta = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        if let Some(name) = name {
            name.clone_into(&mut meta.name);
        }
        if let Some(approval_required) = req.approval_required {
            meta.approval_required = approval_required;
        }
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        meta
    };
    redraw::emit_ui_updated(host, "room_updated").await;
    Ok(meta)
}

pub(crate) async fn set_paused<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetPausedReq,
) -> Result<RoomMeta, HostError> {
    let (meta, was_paused) = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let was_paused = meta.paused;
        meta.paused = req.paused;
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        (meta, was_paused)
    };
    if was_paused && !meta.paused {
        let tree = ops::load_tree(host, &meta.id).await?;
        for sess in tree.sessions.values() {
            if sess.state == SessionState::Open && !sess.has_handler() {
                host.spawn_wake(meta.id.clone(), sess.id.clone());
            }
        }
    }
    redraw::emit_ui_updated(host, "room_paused").await;
    let event = json!({ "room_id": meta.id, "paused": meta.paused });
    let _ = host.emit(TOPIC_ROOM_PAUSED, event).await;
    Ok(meta)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRoomRuntimeReq {
    pub room_id: String,
    #[serde(default)]
    pub runtime: Option<String>,
}

pub(crate) async fn set_room_runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetRoomRuntimeReq,
) -> Result<RoomMeta, HostError> {
    let runtime = crate::runtime_route::normalize_runtime(req.runtime.as_deref());
    let resolved = crate::runtime_route::resolve_target_runtime(host, runtime.as_deref()).await?;
    let meta = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let tree = ops::load_tree(host, &req.room_id).await?;
        if let Some(target) = resolved.as_deref() {
            for sess in tree.sessions.values() {
                if sess.state == SessionState::Open && sess.runtime.is_none() {
                    crate::runtime_route::set_thread_runtime(host, &sess.id, target).await?;
                }
            }
        }
        meta.runtime = runtime;
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        meta
    };
    redraw::emit_ui_updated(host, "room_updated").await;
    Ok(meta)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetSessionRuntimeReq {
    pub room_id: String,
    pub session_id: String,
    #[serde(default)]
    pub runtime: Option<String>,
}

pub(crate) async fn set_session_runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetSessionRuntimeReq,
) -> Result<crate::models::SessionRecord, HostError> {
    let runtime = crate::runtime_route::normalize_runtime(req.runtime.as_deref());
    let updated = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let meta = ops::get_room(host, &req.room_id).await?;
        let mut tree = ops::load_tree(host, &req.room_id).await?;
        let Some(sess) = tree.sessions.get_mut(&req.session_id) else {
            return Err(HostError::new("not_found", "session not found"));
        };
        if sess.state == SessionState::Closed {
            return Err(HostError::new(
                "session_closed",
                "cannot change runtime on a closed session",
            ));
        }
        crate::runtime_route::bind_session_runtime(
            host,
            &req.session_id,
            runtime.as_deref(),
            meta.runtime.as_deref(),
        )
        .await?;
        sess.runtime = runtime;
        let updated = sess.clone();
        store::put_tree(host, &req.room_id, &tree).await?;
        updated
    };
    redraw::emit_ui_updated(host, "session_runtime_changed").await;
    Ok(updated)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetSessionComputeOverrideReq {
    pub room_id: String,
    pub session_id: String,
    #[serde(default)]
    pub provider_id: Option<String>,
}

pub(crate) async fn set_session_compute<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetSessionComputeOverrideReq,
) -> Result<(), HostError> {
    let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
    let tree = ops::load_tree(host, &req.room_id).await?;
    let Some(sess) = tree.sessions.get(&req.session_id) else {
        return Err(HostError::new("not_found", "session not found"));
    };
    if sess.state == SessionState::Closed {
        return Err(HostError::new(
            "session_closed",
            "cannot change compute provider on a closed session",
        ));
    }
    crate::runtime_route::set_session_compute(host, &req.session_id, req.provider_id).await?;
    redraw::emit_ui_updated(host, "session_compute_changed").await;
    Ok(())
}
