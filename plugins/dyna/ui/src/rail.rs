use nacho_contracts::ui::{
    Align, AnimationEasing, AnimationKind, AnimationSpec, Axis, BorderSide, ButtonVariant,
    FontWeightSpec, Justify, NodeStyle, PositionSpec, SurfaceBg, TextSize, UiActionTarget, UiNode,
    UiSurface, UiTone, WindowRegion,
};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::UiSelection;
use crate::new_room;
use crate::rooms::{self, RoomView};
use crate::shell::{
    self, RAIL_PROVIDER_ID, SHELL_ID, SLOT_SESSIONS, UI_SHELL, VIEW_HOME, VIEW_PLUGINS, VIEW_ROOMS,
    VIEW_SESSION, VIEW_SETTINGS,
};
use crate::store::{self, StudioView};

const RAIL_WIDTH: u16 = 56;
const SESSIONS_WIDTH: u16 = 252;
const ICON_BUTTON_BOX: u16 = 28;
const ACCENT_INK: &str = "#FFFFFF";
const BLANK_ICON: &str = "svg:<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 14 14\"/>";

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = rooms::list_rooms(host).await?;
    let selection = api::resolve_selection(host).await?;
    let studio = store::studio_view(host).await?;
    let room_view = studio.active_view == VIEW_ROOMS || studio.active_view == VIEW_SESSION;
    let mut children = vec![rail(&rooms, &selection, &studio)];
    if studio.sidebar_open && room_view {
        let nodes = shell::slot_nodes(host, SLOT_SESSIONS).await;
        if !nodes.is_empty() {
            children.push(sessions_panel(nodes));
        }
    }
    children.extend(new_room::modal(host, &rooms, &studio.active_view).await?);
    let root = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            full_height: true,
            ..NodeStyle::default()
        },
        children,
    };
    Ok(shell::surface(RAIL_PROVIDER_ID, root))
}

fn sessions_panel(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            width: Some(SESSIONS_WIDTH),
            full_height: true,
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::Right),
            animation: Some(AnimationSpec {
                kind: AnimationKind::SlideRight,
                duration_ms: 160,
                easing: AnimationEasing::EaseOut,
                repeat: false,
                live: false,
            }),
            ..NodeStyle::default()
        },
        children,
    }
}

fn rail(rooms: &[RoomView], selection: &UiSelection, studio: &StudioView) -> UiNode {
    let home_variant = if studio.active_view == VIEW_HOME {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Icon
    };
    let mut body = vec![button(
        "dyna.ui.rail.home".to_owned(),
        "Home",
        "house",
        home_variant,
        own_target("ui.select_home", Value::Null),
    )];
    body.extend(rooms.iter().filter(|room| !room.paused).map(|room| {
        let active = (studio.active_view == VIEW_ROOMS || studio.active_view == VIEW_SESSION)
            && selection.active_room_id.as_deref() == Some(room.id.as_str());
        room_tile(room, active)
    }));
    let new_room_action = if rooms.is_empty() && studio.active_view == VIEW_SETTINGS {
        "ui.select_home"
    } else {
        new_room::ACTION_OPEN
    };
    body.push(button(
        "dyna.ui.rail.new-room".to_owned(),
        "Create a room",
        "plus",
        ButtonVariant::Icon,
        own_target(new_room_action, Value::Null),
    ));
    let plugins = shell_view_button(
        "dyna.ui.rail.plugins",
        "Plugins",
        "puzzle",
        VIEW_PLUGINS,
        &studio.active_view,
    );
    let settings = shell_view_button(
        "dyna.ui.rail.settings",
        "Settings",
        "settings",
        VIEW_SETTINGS,
        &studio.active_view,
    );
    let children = vec![
        window_bar(studio.sidebar_open),
        rail_section(10, 6, None, body),
        UiNode::Spacer,
        rail_section(8, 6, Some(BorderSide::Top), vec![plugins, settings]),
    ];
    panel(children)
}

fn shell_view_button(
    id: &str,
    tooltip: &str,
    icon: &str,
    view: &str,
    active_view: &str,
) -> UiNode {
    let variant = if active_view == view {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Icon
    };
    button(
        id.to_owned(),
        tooltip,
        icon,
        variant,
        UiActionTarget {
            service: UI_SHELL.to_owned(),
            plugin_id: SHELL_ID.to_owned(),
            action_id: "set_view".to_owned(),
            payload: json!({ "view": view }),
        },
    )
}

fn window_bar(sidebar_open: bool) -> UiNode {
    let (id, tooltip) = if sidebar_open {
        ("dyna.ui.rail.toggle.hide", "Hide sessions")
    } else {
        ("dyna.ui.rail.toggle.show", "Show sessions")
    };
    let toggle = button(
        id.to_owned(),
        tooltip,
        "panel-left",
        ButtonVariant::Icon,
        UiActionTarget {
            service: UI_SHELL.to_owned(),
            plugin_id: SHELL_ID.to_owned(),
            action_id: "toggle_sidebar".to_owned(),
            payload: Value::Null,
        },
    );
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            height: Some(46),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            border: Some(BorderSide::Bottom),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        children: vec![toggle],
    }
}

fn panel(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            width: Some(RAIL_WIDTH),
            full_height: true,
            align: Some(Align::Stretch),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::Right),
            ..NodeStyle::default()
        },
        children,
    }
}

fn rail_section(
    padding_y: u16,
    gap: u16,
    border: Option<BorderSide>,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            padding_y: Some(padding_y),
            gap: Some(gap),
            align: Some(Align::Center),
            border,
            ..NodeStyle::default()
        },
        children,
    }
}

fn room_tile(room: &RoomView, active: bool) -> UiNode {
    let variant = if active {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Icon
    };
    let tile = button(
        format!("dyna.ui.rail.room.{}", room.id),
        &room.name,
        BLANK_ICON,
        variant,
        own_target("ui.select_room", json!({ "room_id": room.id })),
    );
    let group = format!("dyna.ui.rail.tile.{}", room.id);
    let letters = initials(&room.name);
    let mut children = vec![tile];
    if active {
        children.push(face(&letters, UiTone::Default, Some(ACCENT_INK), None));
    } else {
        children.push(face(&letters, UiTone::Muted, None, None));
        children.push(face(&letters, UiTone::Default, None, Some(group.clone())));
    }
    UiNode::Box {
        style: NodeStyle {
            width: Some(ICON_BUTTON_BOX),
            height: Some(ICON_BUTTON_BOX),
            position: Some(PositionSpec::Relative),
            hover_group: Some(group),
            ..NodeStyle::default()
        },
        children,
    }
}

fn face(letters: &str, tone: UiTone, color: Option<&str>, reveal_on: Option<String>) -> UiNode {
    let label = UiNode::RichText {
        value: letters.to_owned(),
        size: TextSize::Xs,
        tone,
        bold: false,
        mono: false,
        color: color.map(str::to_owned),
        size_px: None,
        weight: Some(FontWeightSpec::Medium),
    };
    UiNode::Box {
        style: NodeStyle {
            width: Some(ICON_BUTTON_BOX),
            height: Some(ICON_BUTTON_BOX),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            position: Some(PositionSpec::Absolute {
                top: Some(0),
                right: None,
                bottom: None,
                left: Some(0),
            }),
            reveal_on_hover_group: reveal_on,
            ..NodeStyle::default()
        },
        children: vec![label],
    }
}

fn initials(name: &str) -> String {
    let letters: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if letters.is_empty() {
        "?".to_owned()
    } else {
        letters
    }
}

fn own_target(action_id: &str, payload: Value) -> UiActionTarget {
    UiActionTarget {
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    }
}

fn button(
    id: String,
    tooltip: &str,
    icon: &str,
    variant: ButtonVariant,
    target: UiActionTarget,
) -> UiNode {
    UiNode::ActionButton {
        id,
        label: None,
        icon: Some(icon.to_owned()),
        tooltip: Some(tooltip.to_owned()),
        variant,
        service: target.service,
        plugin_id: target.plugin_id,
        action_id: target.action_id,
        payload: target.payload,
        field_ids: Vec::new(),
        disabled: false,
    }
}
