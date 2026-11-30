use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, NodeStyle, SurfaceBg, UiActionTarget, UiNode,
    UiSurface, WindowRegion,
};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::rooms::{self, RoomView};
use crate::shell::{
    self, RAIL_PROVIDER_ID, SHELL_ID, UI_SHELL, VIEW_HOME, VIEW_ROOMS, VIEW_SESSION, VIEW_SETTINGS,
};
use crate::store;

const RAIL_WIDTH: u16 = 56;

enum Face {
    Icon(&'static str),
    Text(String),
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = rooms::list_rooms(host).await?;
    let selection = api::resolve_selection(host).await?;
    let studio = store::studio_view(host).await?;
    if !studio.sidebar_open {
        let hidden = UiNode::Box {
            style: NodeStyle::default(),
            children: Vec::new(),
        };
        return Ok(shell::surface(RAIL_PROVIDER_ID, hidden));
    }
    let home_variant = if studio.active_view == VIEW_HOME {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Icon
    };
    let mut children = vec![
        window_bar(),
        button(
            "dyna.ui.rail.home".to_owned(),
            "Home",
            Face::Icon("house"),
            home_variant,
            own_target("ui.select_home", Value::Null),
        ),
    ];
    children.extend(rooms.iter().map(|room| {
        let active = (studio.active_view == VIEW_ROOMS || studio.active_view == VIEW_SESSION)
            && selection.active_room_id.as_deref() == Some(room.id.as_str());
        room_tile(room, active)
    }));
    children.push(UiNode::Spacer);
    children.push(button(
        "dyna.ui.rail.settings".to_owned(),
        "Settings",
        Face::Icon("settings"),
        ButtonVariant::Icon,
        UiActionTarget {
            service: UI_SHELL.to_owned(),
            plugin_id: SHELL_ID.to_owned(),
            action_id: "set_view".to_owned(),
            payload: json!({ "view": VIEW_SETTINGS }),
        },
    ));
    let root = panel(children);
    Ok(shell::surface(RAIL_PROVIDER_ID, root))
}

fn window_bar() -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            width: Some(RAIL_WIDTH),
            height: Some(46),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        children: Vec::new(),
    }
}

fn panel(children: Vec<UiNode>) -> UiNode {
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            width: Some(RAIL_WIDTH),
            padding_y: Some(10),
            full_height: true,
            align: Some(Align::Center),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::Right),
            ..NodeStyle::default()
        },
        children,
    }
}

fn room_tile(room: &RoomView, active: bool) -> UiNode {
    let variant = if active {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Secondary
    };
    button(
        format!("dyna.ui.rail.room.{}", room.id),
        &room.name,
        Face::Text(initials(&room.name)),
        variant,
        own_target("ui.select_room", json!({ "room_id": room.id })),
    )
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
    face: Face,
    variant: ButtonVariant,
    target: UiActionTarget,
) -> UiNode {
    let (label, icon) = match face {
        Face::Icon(name) => (None, Some(name.to_owned())),
        Face::Text(text) => (Some(text), None),
    };
    UiNode::ActionButton {
        id,
        label,
        icon,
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
