use dyna_room::api::RoomSummary;
use dyna_room::types::SessionState;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiSurface, UiTone,
};
use serde_json::json;

use crate::host::{Host, HostError, call_void};
use crate::manifest::{ID, SERVICE, UI_SHELL};
use crate::rooms;
use crate::ui::{UI_PLUGIN_ID, UI_SERVICE};

pub(crate) const SLOT: &str = "home_cards";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms-ui.home-card";
pub(crate) const PRIORITY: i32 = 0;

pub(crate) async fn register<H: Host + ?Sized>(host: &H) {
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT,
        "priority": PRIORITY,
    });
    let _ = call_void(host, UI_SHELL, "register_slot_provider", &provider).await;
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let mut rows = Vec::new();
    for room in rooms::list_rooms(host)
        .await?
        .rooms
        .into_iter()
        .filter(|room| !room.paused)
    {
        let count = rooms::list_sessions(host, &room.id)
            .await?
            .sessions
            .iter()
            .filter(|entry| entry.session.state != SessionState::Closed)
            .count();
        rows.push(room_row(&room, count));
    }
    if rows.is_empty() {
        rows.push(UiNode::Box {
            style: row_style(),
            children: vec![
                icon_tile("users", UiTone::Muted),
                text("No rooms yet".to_owned(), TextSize::Sm, UiTone::Muted, false),
            ],
        });
    }
    Ok(UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root: group("ROOMS", rows),
    })
}

pub(crate) fn session_count_label(count: usize) -> String {
    match count {
        1 => "1 session".to_owned(),
        n => format!("{n} sessions"),
    }
}

fn group(heading: &str, items: Vec<UiNode>) -> UiNode {
    let mut rows = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(item);
    }
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            ..NodeStyle::default()
        },
        children: vec![
            text(heading.to_owned(), TextSize::Xs, UiTone::Muted, true),
            UiNode::Box {
                style: NodeStyle {
                    axis: Axis::Vertical,
                    radius: Some(12),
                    bg: Some(SurfaceBg::Card),
                    border: Some(BorderSide::All),
                    ..NodeStyle::default()
                },
                children: rows,
            },
        ],
    }
}

fn row_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    }
}

fn icon_tile(name: &str, tone: UiTone) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            width: Some(32),
            height: Some(32),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        children: vec![UiNode::Icon {
            name: name.to_owned(),
            size: Some(15),
            tone,
            color: None,
        }],
    }
}

fn text(value: String, size: TextSize, tone: UiTone, bold: bool) -> UiNode {
    UiNode::RichText {
        value,
        size,
        tone,
        bold,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }
}

fn room_row(room: &RoomSummary, open_sessions: usize) -> UiNode {
    let name = vec![text(room.name.clone(), TextSize::Sm, UiTone::Default, true)];
    let info = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        children: vec![
            UiNode::Row {
                gap: 8,
                children: name,
            },
            text(
                session_count_label(open_sessions),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    };
    UiNode::Clickable {
        id: format!("dyna.rooms-ui.home.room.{}", room.id),
        style: row_style(),
        active: false,
        service: UI_SERVICE.to_owned(),
        plugin_id: UI_PLUGIN_ID.to_owned(),
        action_id: "ui.select_room".to_owned(),
        payload: json!({ "room_id": room.id }),
        children: vec![
            icon_tile("users", UiTone::Default),
            info,
            UiNode::Icon {
                name: "chevron-right".to_owned(),
                size: Some(14),
                tone: UiTone::Muted,
                color: None,
            },
        ],
        context_menu: Vec::new(),
    }
}
