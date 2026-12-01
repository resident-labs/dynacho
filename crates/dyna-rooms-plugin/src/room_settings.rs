use serde::Deserialize;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::models::RoomMeta;
use crate::ops;
use crate::store::{self, NS_META, room_key};
use crate::ui;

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
    ui::emit_ui_updated(host, "room_updated").await;
    Ok(meta)
}
