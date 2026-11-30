use dyna_room::types::{Principal, SessionState};
use nacho_contracts::ui::{Axis, BorderSide, NodeStyle, ScrollMode, SurfaceBg, UiNode, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{self, RoomSummary};
use crate::ui;

const PANEL_WIDTH: u16 = 280;
const TREE_SCROLL_ID_PREFIX: &str = "dyna.rooms.tree-scroll.";
const NEW_SESSION_FIELD_PREFIX: &str = "dyna.rooms.new-session.";

#[derive(Deserialize)]
struct NewSessionPayload {
    text: String,
}

pub(crate) fn panel(active: &RoomSummary, tree: UiNode) -> UiNode {
    let label = UiNode::Text {
        value: "Sessions".to_owned(),
        tone: UiTone::Muted,
        bold: false,
    };
    let scroll = UiNode::Scroll {
        id: format!("{TREE_SCROLL_ID_PREFIX}{}", active.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![label, tree],
    };
    let input = UiNode::TextInput {
        field_id: format!("{NEW_SESSION_FIELD_PREFIX}{}", active.id),
        placeholder: "New session".to_owned(),
        value: String::new(),
        icon: None,
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("rooms.new_session".to_owned()),
    };
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(12),
            width: Some(PANEL_WIDTH),
            padding_x: Some(16),
            padding_y: Some(16),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::Left),
            ..NodeStyle::default()
        },
        children: vec![scroll, input],
    }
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
