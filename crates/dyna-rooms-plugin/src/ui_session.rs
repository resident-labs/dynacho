use dyna_room::types::{Principal, SessionState, Surface};
use nacho_contracts::ui::{Axis, NodeStyle, UiNode, UiSurface, UiTone};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{self, OwnerPostReq, RoomsState};
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::FeedEntry;
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::ui::{self, UI_PLUGIN_ID, UI_SERVICE, UI_SHELL};
use crate::ui_feed;

pub(crate) const SLOT: &str = "dyna_rooms_session";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.session-view";
const VIEW_ID: &str = "dyna.session";
const SCROLL_ID_PREFIX: &str = "dyna.rooms.session-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.session-composer.";

#[derive(Deserialize)]
struct PostDmPayload {
    text: String,
}

pub(crate) async fn register<H: Host + ?Sized>(host: &H) {
    let view = json!({
        "id": VIEW_ID,
        "plugin_id": ID,
        "title": "Session",
        "icon": "users",
        "slot": SLOT,
        "order": 11,
    });
    let _ = call_void(host, UI_SHELL, "register_view", &view).await;
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT,
        "priority": 10,
    });
    let _ = call_void(host, UI_SHELL, "register_slot_provider", &provider).await;
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let active = ui::select_active_room(&rooms, selection.active_room_id.as_deref());
    let Some(active) = active else {
        return Ok(ui::surface(PROVIDER_ID, muted("No session selected")));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let selected = sessions
        .iter()
        .find(|s| selection.active_session_id.as_deref() == Some(s.session.id.as_str()));
    let Some(selected) = selected else {
        return Ok(ui::surface(PROVIDER_ID, muted("No session selected")));
    };
    let rows = ui_feed::window(host, &active.id)
        .await?
        .iter()
        .filter(|entry| in_dm(entry, &selected.session.id))
        .map(|entry| ui_feed::row(entry, &sessions))
        .collect();
    let scroll_id = format!("{SCROLL_ID_PREFIX}{}", selected.session.id);
    let composer = ui_feed::composer(
        format!("{COMPOSER_FIELD_PREFIX}{}", selected.session.id),
        format!("Message {}", selected.session.name),
        "rooms.post_dm",
    );
    let style = NodeStyle {
        axis: Axis::Vertical,
        flex_grow: Some(1),
        ..NodeStyle::default()
    };
    let children = vec![
        header(active, selected),
        ui_feed::tail_scroll(scroll_id, rows),
        composer,
    ];
    Ok(ui::surface(PROVIDER_ID, UiNode::Box { style, children }))
}

fn muted(text: &str) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            padding_x: Some(24),
            padding_y: Some(20),
            ..NodeStyle::default()
        },
        children: vec![UiNode::Text {
            value: text.to_owned(),
            tone: UiTone::Muted,
            bold: false,
        }],
    }
}

fn header(room: &RoomSummary, selected: &SessionSummary) -> UiNode {
    let (label, tone) = match (selected.session.state, selected.busy) {
        (SessionState::Closed, _) => ("closed", UiTone::Danger),
        (_, true) => ("busy", UiTone::Success),
        (_, false) => ("idle", UiTone::Muted),
    };
    let back = UiNode::Clickable {
        id: format!("dyna.rooms.session-back.{}", room.id),
        style: NodeStyle::default(),
        active: false,
        service: UI_SERVICE.to_owned(),
        plugin_id: UI_PLUGIN_ID.to_owned(),
        action_id: "ui.select_room".to_owned(),
        payload: json!({ "room_id": room.id }),
        children: vec![UiNode::Text {
            value: room.name.clone(),
            tone: UiTone::Muted,
            bold: false,
        }],
        context_menu: Vec::new(),
    };
    let row = UiNode::Row {
        gap: 8,
        children: vec![
            back,
            UiNode::Text {
                value: "/".to_owned(),
                tone: UiTone::Muted,
                bold: false,
            },
            UiNode::Text {
                value: selected.session.name.clone(),
                tone: UiTone::Default,
                bold: true,
            },
            UiNode::Badge {
                label: label.to_owned(),
                tone,
            },
        ],
    };
    UiNode::Box {
        style: NodeStyle {
            padding_x: Some(24),
            padding_y: Some(12),
            ..NodeStyle::default()
        },
        children: vec![row],
    }
}

fn in_dm(entry: &FeedEntry, session_id: &str) -> bool {
    match (&entry.from, entry.surface) {
        (Principal::Owner, Surface::Dm) => entry
            .post
            .mentions
            .iter()
            .any(|m| m.session_id() == Some(session_id)),
        (Principal::Session { session }, Surface::Feed | Surface::Dm) => {
            session == session_id && entry.post.mentions.is_empty()
        }
        (Principal::Session { session }, Surface::Session) => {
            session == session_id && entry.post.mentions == [Principal::Owner]
        }
        _ => false,
    }
}

pub(crate) async fn post_dm<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let PostDmPayload { text } = decode(payload)?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_session", "no session is selected"));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let target = sessions
        .iter()
        .find(|s| selection.active_session_id.as_deref() == Some(s.session.id.as_str()))
        .filter(|s| s.session.state != SessionState::Closed)
        .ok_or_else(|| HostError::new("no_session", "no open session is selected"))?;
    let req = OwnerPostReq {
        room_id: active.id.clone(),
        text,
        mentions: vec![target.session.name.clone()],
        reply_to: String::new(),
    };
    encode(&api::owner_post(state, host, Surface::Dm, req).await?)
}
