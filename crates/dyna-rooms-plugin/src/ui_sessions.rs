use dyna_room::types::{Principal, SessionState};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, ScrollMode, TextSize, UiNode, UiSurface, UiTone,
    WindowRegion,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{self, RoomSummary, SessionSummary};
use crate::ui::{self, UI_PLUGIN_ID, UI_SERVICE};

pub(crate) const SLOT: &str = "dyna.sessions";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.sessions-panel";
const SCROLL_ID_PREFIX: &str = "dyna.rooms.sessions-scroll.";
const NEW_SESSION_FIELD_PREFIX: &str = "dyna.rooms.new-session.";
const INDENT_PER_LEVEL: u16 = 12;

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
    let cards = ordered
        .iter()
        .map(|summary| {
            let selected =
                selection.active_session_id.as_deref() == Some(summary.session.id.as_str());
            card(&active.id, summary, &ordered, selected)
        })
        .collect();
    let scroll = UiNode::Scroll {
        id: format!("{SCROLL_ID_PREFIX}{}", active.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            padding_x: Some(8),
            padding_y: Some(6),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: cards,
    };
    let root = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            full_height: true,
            ..NodeStyle::default()
        },
        children: vec![top_bar(active), new_session_input(active), scroll],
    };
    Ok(ui::surface(PROVIDER_ID, root))
}

fn label(value: &str, size: TextSize, tone: UiTone, bold: bool) -> UiNode {
    UiNode::RichText {
        value: value.to_owned(),
        size,
        tone,
        bold,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }
}

fn top_bar(active: &RoomSummary) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            height: Some(46),
            padding_x: Some(12),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            border: Some(BorderSide::Bottom),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        children: vec![label(&active.name, TextSize::Sm, UiTone::Default, true)],
    }
}

fn new_session_input(active: &RoomSummary) -> UiNode {
    let input = UiNode::TextInput {
        field_id: format!("{NEW_SESSION_FIELD_PREFIX}{}", active.id),
        placeholder: "New session".to_owned(),
        value: String::new(),
        icon: Some("plus".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some("rooms.new_session".to_owned()),
    };
    UiNode::Box {
        style: NodeStyle {
            padding_x: Some(10),
            padding_y: Some(8),
            ..NodeStyle::default()
        },
        children: vec![input],
    }
}

fn bar(left: UiNode, right: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            height: Some(18),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(6),
            ..NodeStyle::default()
        },
        children: vec![
            left,
            UiNode::Row {
                gap: 5,
                children: right,
            },
        ],
    }
}

fn top_row(summary: &SessionSummary, selected: bool) -> UiNode {
    let mut busy = Vec::new();
    if summary.busy {
        busy.push(UiNode::Spinner {
            label: None,
            size: Some(12),
        });
        busy.push(label("Working", TextSize::Xs, UiTone::Accent, true));
    }
    let name = label(
        &summary.session.name,
        TextSize::Sm,
        UiTone::Default,
        selected,
    );
    bar(name, busy)
}

fn bottom_row(summary: &SessionSummary, open: &[&SessionSummary]) -> UiNode {
    let session = &summary.session;
    let mut counts = Vec::new();
    let state_line = if summary.depth == 0 {
        let children = open
            .iter()
            .filter(|s| s.session.parent.as_deref() == Some(session.id.as_str()))
            .count();
        if children > 0 {
            counts.push(label(
                &format!("+{children}"),
                TextSize::Xs,
                UiTone::Warning,
                true,
            ));
        }
        "root".to_owned()
    } else {
        open.iter()
            .find(|s| session.parent.as_deref() == Some(s.session.id.as_str()))
            .map_or_else(|| "session".to_owned(), |s| s.session.name.clone())
    };
    bar(
        label(&state_line, TextSize::Xs, UiTone::Muted, false),
        counts,
    )
}

fn card(
    room_id: &str,
    summary: &SessionSummary,
    open: &[&SessionSummary],
    selected: bool,
) -> UiNode {
    let session = &summary.session;
    let group_id = format!("dyna.rooms.session-row.{}", session.id);
    let clickable = UiNode::Clickable {
        id: format!("dyna.rooms.select_session.{}", session.id),
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(10),
            padding_y: Some(9),
            gap: Some(5),
            radius: Some(9),
            flex_grow: Some(1),
            hover_group: Some(group_id),
            ..NodeStyle::default()
        },
        active: selected,
        service: UI_SERVICE.to_owned(),
        plugin_id: UI_PLUGIN_ID.to_owned(),
        action_id: "ui.select_session".to_owned(),
        payload: json!({ "room_id": room_id, "session_id": session.id }),
        children: vec![top_row(summary, selected), bottom_row(summary, open)],
        context_menu: Vec::new(),
    };
    let indent = u16::try_from(summary.depth)
        .unwrap_or(u16::MAX)
        .saturating_mul(INDENT_PER_LEVEL);
    if indent == 0 {
        return clickable;
    }
    let spacer = UiNode::Box {
        style: NodeStyle {
            width: Some(indent),
            ..NodeStyle::default()
        },
        children: Vec::new(),
    };
    UiNode::Row {
        gap: 0,
        children: vec![spacer, clickable],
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
