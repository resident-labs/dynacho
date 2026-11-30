use dyna_room::types::{Principal, SessionState};
use nacho_contracts::ui::UiSurface;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::ops;
use crate::sidebar::render::sidebar;
use crate::ui;

pub(crate) const SLOT: &str = "dyna.sessions";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.sessions-panel";

#[derive(Deserialize)]
struct NewSessionPayload {
    text: String,
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_room", "no room is selected"));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let ordered = ui::order_open_tree(&sessions);
    let root = sidebar(active, selection.active_session_id.as_deref(), &ordered);
    Ok(ui::surface(PROVIDER_ID, root))
}

pub(crate) async fn new_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let NewSessionPayload { text } = decode(payload)?;
    let name = text.trim();
    if name.is_empty() {
        return Ok(Value::Null);
    }
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_room", "no room is selected"));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let parent = sessions
        .iter()
        .find(|s| selection.active_session_id.as_deref() == Some(s.session.id.as_str()))
        .filter(|s| s.session.state != SessionState::Closed)
        .map(|s| s.session.id.clone());
    let req = decode(json!({
        "room_id": active.id,
        "name": name,
        "parent": parent,
    }))?;
    encode(&ops::start_session(state, host, Principal::Owner, req).await?)
}
