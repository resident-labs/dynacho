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
