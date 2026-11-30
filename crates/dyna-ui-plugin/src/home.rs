use nacho_contracts::ui::{Axis, NodeStyle, UiNode, UiSurface, UiTone};
use serde_json::json;

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::rooms::{self, RoomView};
use crate::shell::{self, HOME_PROVIDER_ID, SLOT_HOME_CARDS};

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let mut children = Vec::new();
    for room in rooms::list_rooms(host).await? {
        let count = rooms::open_session_count(host, &room.id).await?;
        children.push(room_row(&room, count));
    }
    let mut sections = vec![
        UiNode::Row {
            gap: 8,
            children: vec![UiNode::Text {
                value: "Home".to_owned(),
                tone: UiTone::Default,
                bold: true,
            }],
        },
        UiNode::Column { gap: 4, children },
    ];
    sections.extend(shell::slot_nodes(host, SLOT_HOME_CARDS).await);
    let root = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(16),
            padding_x: Some(24),
            padding_y: Some(20),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        children: sections,
    };
    Ok(shell::surface(HOME_PROVIDER_ID, root))
}

pub(crate) fn session_count_label(count: usize) -> String {
    match count {
        1 => "1 session".to_owned(),
        n => format!("{n} sessions"),
    }
}

fn room_row(room: &RoomView, open_sessions: usize) -> UiNode {
    let mut items = vec![
        UiNode::Text {
            value: room.name.clone(),
            tone: UiTone::Default,
            bold: true,
        },
        UiNode::Text {
            value: session_count_label(open_sessions),
            tone: UiTone::Muted,
            bold: false,
        },
    ];
    if room.paused {
        items.push(UiNode::Badge {
            label: "Paused".to_owned(),
            tone: UiTone::Warning,
        });
    }
    UiNode::Clickable {
        id: format!("dyna.ui.home.room.{}", room.id),
        style: NodeStyle {
            padding_x: Some(8),
            padding_y: Some(6),
            ..NodeStyle::default()
        },
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "ui.select_room".to_owned(),
        payload: json!({ "room_id": room.id }),
        children: vec![UiNode::Row {
            gap: 8,
            children: items,
        }],
        context_menu: Vec::new(),
    }
}
