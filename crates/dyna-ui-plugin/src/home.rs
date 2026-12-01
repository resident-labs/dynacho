use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, ScrollMode, SurfaceBg, TextSize,
    UiNode, UiSurface, UiTone,
};
use serde_json::{Value, json};

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::rooms::{self, RoomView};
use crate::shell::{self, HOME_PROVIDER_ID, SLOT_HOME_CARDS};
use crate::store;

pub(crate) const ACTION_DISMISS_NOTICE: &str = "ui.dismiss_notice";

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let mut rows = Vec::new();
    for room in rooms::list_rooms(host)
        .await?
        .into_iter()
        .filter(|room| !room.paused)
    {
        let count = rooms::open_session_count(host, &room.id).await?;
        rows.push(room_row(&room, count));
    }
    if rows.is_empty() {
        rows.push(UiNode::Box {
            style: row_style(),
            children: vec![
                icon_tile("users", UiTone::Muted),
                text(
                    "No rooms yet".to_owned(),
                    TextSize::Sm,
                    UiTone::Muted,
                    false,
                ),
            ],
        });
    }
    let mut sections = vec![title()];
    let notice = store::notice(host).await?;
    if !notice.is_empty() {
        sections.push(notice_row(notice));
    }
    sections.push(group("ROOMS", rows));
    sections.extend(shell::slot_nodes(host, SLOT_HOME_CARDS).await);
    let root = UiNode::Scroll {
        id: "dyna.ui.home-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(32),
            padding_y: Some(28),
            ..NodeStyle::default()
        },
        mode: ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![UiNode::Box {
            style: NodeStyle {
                axis: Axis::Vertical,
                max_width: Some(660),
                center_x: true,
                gap: Some(18),
                ..NodeStyle::default()
            },
            children: sections,
        }],
    };
    Ok(shell::surface(HOME_PROVIDER_ID, root))
}

fn title() -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            ..NodeStyle::default()
        },
        children: vec![
            text("Home".to_owned(), TextSize::Lg, UiTone::Default, true),
            text(
                "Your rooms, the machines they run on, and the model accounts they use.".to_owned(),
                TextSize::Xs,
                UiTone::Muted,
                false,
            ),
        ],
    }
}

fn notice_row(message: String) -> UiNode {
    let dismiss = UiNode::ActionButton {
        id: "dyna.ui.home.notice-dismiss".to_owned(),
        label: None,
        icon: Some("x".to_owned()),
        tooltip: Some("Dismiss".to_owned()),
        variant: ButtonVariant::Icon,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_DISMISS_NOTICE.to_owned(),
        payload: Value::Null,
        field_ids: Vec::new(),
        disabled: false,
    };
    let left = UiNode::Row {
        gap: 8,
        children: vec![
            UiNode::Icon {
                name: "info".to_owned(),
                size: Some(14),
                tone: UiTone::Muted,
                color: None,
            },
            text(message, TextSize::Xs, UiTone::Default, false),
        ],
    };
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(10),
            padding_x: Some(14),
            padding_y: Some(6),
            radius: Some(10),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        children: vec![left, dismiss],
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

pub(crate) fn session_count_label(count: usize) -> String {
    match count {
        1 => "1 session".to_owned(),
        n => format!("{n} sessions"),
    }
}

fn room_row(room: &RoomView, open_sessions: usize) -> UiNode {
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
        id: format!("dyna.ui.home.room.{}", room.id),
        style: row_style(),
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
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
