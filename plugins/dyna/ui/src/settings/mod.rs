use dyna_ui_nodes::{self as nodes, Action, section_title};
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiActionRes,
    UiNode, UiSurface, UiTone, WindowRegion,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, SERVICE};
use crate::rooms::RoomView;
use crate::shell::{self, SETTINGS_PROVIDER_ID};
use crate::store::{self, StudioView};

pub(crate) mod room_machines;
pub(crate) mod room_repos;
pub(crate) mod rooms;
pub(crate) mod runtimes;

pub(crate) const ACTION_SET_TAB: &str = "ui.set_settings_tab";
const DEFAULT_TAB: &str = "accounts";

const SECTIONS: [(&str, &str, &str); 3] = [
    ("appearance", "Appearance", "monitor"),
    ("runtimes", "Runtimes", "cpu"),
    ("rooms", "Rooms", "users"),
];

#[derive(Debug, Clone, Deserialize)]
struct ExtraSection {
    id: String,
    label: String,
    icon: String,
    slot: String,
}

#[derive(Debug, Default, Deserialize)]
struct ShellExtRes {
    #[serde(default)]
    settings_sections: Vec<ExtraSection>,
}

async fn load_extra_sections<H: Host + ?Sized>(host: &H) -> Vec<ExtraSection> {
    call_json::<_, _, ShellExtRes>(host, "service.ui.shell", "list_extensions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |ext| ext.settings_sections)
        .into_iter()
        .filter(|s| !SECTIONS.iter().any(|(id, _, _)| *id == s.id))
        .collect()
}

pub(crate) async fn handle<H: Host + ?Sized>(
    host: &H,
    action_id: &str,
    payload: &Value,
) -> Option<Result<UiActionRes, HostError>> {
    match action_id {
        runtimes::ACTION_SET_DEFAULT => Some(runtimes::set_default(host, payload).await),
        rooms::ACTION_OPEN_ROOM => Some(rooms::open(host, payload).await),
        rooms::ACTION_RENAME => Some(rooms::rename(host, payload).await),
        rooms::ACTION_APPROVAL => Some(rooms::set_approval(host, payload).await),
        rooms::ACTION_RUNTIME => Some(rooms::set_runtime(host, payload).await),
        room_repos::ACTION_ADD => Some(room_repos::add(host, payload).await),
        room_repos::ACTION_SET_PR_EVENTS => Some(room_repos::set_pr_events(host, payload).await),
        room_repos::ACTION_REMOVE => Some(room_repos::remove(host, payload).await),
        room_machines::ACTION_SET_ELIGIBILITY => {
            Some(room_machines::set_eligibility(host, payload).await)
        }
        _ => None,
    }
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let studio = store::studio_view(host).await?;
    let stored = store::settings_tab(host).await?;
    Ok(shell::surface(SETTINGS_PROVIDER_ID, page(host, &studio, &stored).await))
}

async fn page<H: Host + ?Sized>(host: &H, studio: &StudioView, stored: &str) -> UiNode {
    let extras = load_extra_sections(host).await;
    let tab = active_tab(stored, &extras);
    let label = tab_label(&tab, &extras);
    let rooms = crate::rooms::list_rooms(host).await;
    let runtimes = runtimes::list(host).await;
    let nav = settings_nav(NavView {
        current: &tab,
        studio,
        extras: &extras,
        runtimes: &runtimes,
        room_count: rooms.as_ref().ok().map(Vec::len),
    });
    let pane_children = pane_content(
        host,
        &PaneView {
            current: &tab,
            studio,
            extras: &extras,
            runtimes: &runtimes,
            rooms: rooms.as_deref(),
        },
    )
    .await;
    let pane = UiNode::Scroll {
        id: "settings-scroll".to_owned(),
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            padding_x: Some(32),
            padding_y: Some(28),
            animation: Some(nodes::fade_in()),
            ..NodeStyle::default()
        },
        mode: nacho_contracts::ui::ScrollMode::Standard,
        on_near_start: None,
        on_near_end: None,
        children: vec![nodes::centered(660, 18, pane_children)],
    };
    let split = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![nav, pane],
    );
    nodes::stage(vec![top_bar(&label), split])
}

struct PaneView<'a> {
    current: &'a str,
    studio: &'a StudioView,
    extras: &'a [ExtraSection],
    runtimes: &'a ListRuntimesRes,
    rooms: Result<&'a [RoomView], &'a HostError>,
}

async fn pane_content<H: Host + ?Sized>(host: &H, view: &PaneView<'_>) -> Vec<UiNode> {
    let mut children = Vec::new();
    if let Some(extra) = view.extras.iter().find(|s| s.id == view.current) {
        let extra_nodes = shell::slot_nodes(host, &extra.slot).await;
        if extra_nodes.is_empty() {
            children.push(section_title(&extra.label, "No content rendered."));
        } else {
            children.extend(extra_nodes);
        }
        return children;
    }
    if view.current == "runtimes" {
        children.push(runtimes::section(view.runtimes));
        return children;
    }
    if view.current == "rooms" {
        children.push(rooms::section(host, view.rooms).await);
        return children;
    }
    children.push(appearance_section(view.studio));
    children
}

fn active_tab(tab: &str, extras: &[ExtraSection]) -> String {
    if SECTIONS.iter().any(|(id, _, _)| *id == tab) || extras.iter().any(|s| s.id == tab) {
        return tab.to_owned();
    }
    extras
        .iter()
        .find(|s| s.id == DEFAULT_TAB)
        .or_else(|| extras.first())
        .map_or_else(|| "appearance".to_owned(), |s| s.id.clone())
}

fn tab_label(tab: &str, extras: &[ExtraSection]) -> String {
    if let Some(extra) = extras.iter().find(|s| s.id == tab) {
        return extra.label.clone();
    }
    SECTIONS
        .iter()
        .find(|(id, _, _)| *id == tab)
        .map_or("Appearance", |(_, label, _)| *label)
        .to_owned()
}

fn top_bar(label: &str) -> UiNode {
    let left = vec![nodes::row(
        6,
        vec![
            nodes::text("Settings", TextSize::Sm, UiTone::Muted),
            nodes::text("/", TextSize::Sm, UiTone::Muted),
            nodes::bold(label, TextSize::Sm, UiTone::Default),
        ],
    )];
    let back = Action::new(ID, "settings-back", "service.ui.shell", "back")
        .icon("x")
        .tooltip("Back")
        .variant(ButtonVariant::Icon)
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(46),
            padding_x: Some(18),
            border: Some(BorderSide::Bottom),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            window_region: WindowRegion::Drag,
            ..NodeStyle::default()
        },
        vec![nodes::row(10, left), back],
    )
}

struct NavView<'a> {
    current: &'a str,
    studio: &'a StudioView,
    extras: &'a [ExtraSection],
    runtimes: &'a ListRuntimesRes,
    room_count: Option<usize>,
}

fn settings_nav(view: NavView<'_>) -> UiNode {
    let mut items = vec![nodes::boxed(
        NodeStyle {
            padding_x: Some(8),
            padding_y: Some(6),
            ..NodeStyle::default()
        },
        vec![nodes::text("Configuration", TextSize::Xs, UiTone::Muted)],
    )];
    let [appearance, runtimes, rooms] = SECTIONS;
    items.push(built_in_item(&view, appearance));
    for extra in view.extras {
        items.push(settings_nav_item(
            &extra.id,
            &extra.label,
            &extra.icon,
            None,
            view.current == extra.id,
        ));
    }
    items.push(built_in_item(&view, runtimes));
    items.push(built_in_item(&view, rooms));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            width: Some(212),
            full_height: true,
            padding_x: Some(10),
            padding_y: Some(12),
            gap: Some(2),
            bg: Some(SurfaceBg::Panel),
            border: Some(BorderSide::Right),
            ..NodeStyle::default()
        },
        items,
    )
}

fn built_in_item(view: &NavView<'_>, (id, label, icon): (&str, &str, &str)) -> UiNode {
    let badge = match id {
        "rooms" => view.room_count.map(|count| count.to_string()),
        "runtimes" => Some(if view.runtimes.default_runtime_id == "local" {
            "Local".to_owned()
        } else {
            "Remote".to_owned()
        }),
        _ if view.studio.theme_mode == "light" => Some("Light".to_owned()),
        _ => Some("Dark".to_owned()),
    };
    settings_nav_item(id, label, icon, badge, view.current == id)
}

fn settings_nav_item(
    id: &str,
    label: &str,
    icon: &str,
    badge: Option<String>,
    active: bool,
) -> UiNode {
    UiNode::ListItem {
        id: format!("settings-tab-{id}"),
        icon: Some(icon.to_owned()),
        title: label.to_owned(),
        subtitle: None,
        trailing: None,
        badge,
        active,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_SET_TAB.to_owned(),
        payload: json!({ "tab": id }),
    }
}

pub(super) fn settings_group_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Vertical,
        radius: Some(12),
        bg: Some(SurfaceBg::Card),
        border: Some(BorderSide::All),
        ..NodeStyle::default()
    }
}

fn group_row(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(14),
            padding_x: Some(16),
            padding_y: Some(14),
            ..NodeStyle::default()
        },
        children,
    )
}

fn appearance_section(studio: &StudioView) -> UiNode {
    let heading = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Appearance & Window", TextSize::Lg, UiTone::Default),
            nodes::text(
                "Customize window decorations and theme mode.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let titlebar_row = toggle_setting_row(ToggleRowSpec {
        id: "settings-system-titlebar",
        title: "System titlebar",
        subtitle: "Show native OS window decorations instead of integrated Mac-style controls.",
        checked: studio.use_system_titlebar,
        service: "service.ui.shell",
        action_id: "set_system_titlebar",
        payload: json!({}),
    });
    let dark_mode_row = toggle_setting_row(ToggleRowSpec {
        id: "settings-dark-mode",
        title: "Dark mode",
        subtitle: "Use OLED dark canvas or crisp light appearance.",
        checked: studio.theme_mode != "light",
        service: "service.ui.theme",
        action_id: "toggle_mode",
        payload: json!({}),
    });
    let card = nodes::boxed(
        settings_group_style(),
        vec![
            group_row(vec![titlebar_row]),
            UiNode::Divider,
            group_row(vec![dark_mode_row]),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(16),
            ..NodeStyle::default()
        },
        vec![heading, card],
    )
}

struct ToggleRowSpec<'a> {
    id: &'a str,
    title: &'a str,
    subtitle: &'a str,
    checked: bool,
    service: &'a str,
    action_id: &'a str,
    payload: Value,
}

fn toggle_setting_row(spec: ToggleRowSpec<'_>) -> UiNode {
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(spec.title, TextSize::Sm, UiTone::Default),
            nodes::text(spec.subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let toggle = UiNode::ToggleSwitch {
        id: spec.id.to_owned(),
        label: None,
        checked: spec.checked,
        service: spec.service.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: spec.action_id.to_owned(),
        payload: spec.payload,
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            ..NodeStyle::default()
        },
        vec![copy, toggle],
    )
}
