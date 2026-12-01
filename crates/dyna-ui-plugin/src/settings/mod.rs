use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode,
    UiTone, WindowRegion,
};
use serde::Deserialize;
use serde_json::{Value, json};

use self::nodes::Action;
use self::stubs::{
    PermissionsView, ProjectsView, ProvidersView, StudioState, chat, load_permissions,
    permissions_section, projects, projects_section, providers, providers_section, runtime,
    runtimes_section,
};
use crate::host::{Host, call_json};
use crate::manifest::{ID, SERVICE};

mod nodes;
mod stubs;

const SECTIONS: [(&str, &str, &str); 5] = [
    ("models", "Models", "sparkles"),
    ("runtimes", "Runtimes", "cpu"),
    ("workspaces", "Workspaces", "folder"),
    ("appearance", "Appearance", "monitor"),
    ("permissions", "Permissions", "shield"),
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

async fn load_extra_sections<H: Host>(host: &H) -> Vec<ExtraSection> {
    call_json::<_, _, ShellExtRes>(host, "service.ui.shell", "list_extensions", &Value::Null)
        .await
        .map_or_else(|_| Vec::new(), |ext| ext.settings_sections)
        .into_iter()
        .filter(|s| !SECTIONS.iter().any(|(id, _, _)| *id == s.id))
        .collect()
}

pub(crate) async fn page<H: Host>(host: &H, studio: &StudioState) -> UiNode {
    let extras = load_extra_sections(host).await;
    let tab = active_tab(studio, &extras);
    let label = tab_label(&tab, &extras);
    let providers = providers::load(host, &studio.selected_provider_id).await;
    let runtimes = runtime::list(host).await;
    let projects = projects::load(host).await;
    let perms = load_permissions(host).await;
    let view = NavView {
        current: &tab,
        studio,
        providers: &providers,
        runtimes: &runtimes,
        projects: &projects,
        extras: &extras,
    };
    let nav = settings_nav(view);
    let pane_children = pane_content(
        host,
        &NavView {
            current: &tab,
            studio,
            providers: &providers,
            runtimes: &runtimes,
            projects: &projects,
            extras: &extras,
        },
        perms.as_ref(),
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
    nodes::stage(vec![top_bar(&label, studio.sidebar_open), split])
}

async fn pane_content<H: Host>(
    host: &H,
    view: &NavView<'_>,
    perms: Option<&PermissionsView>,
) -> Vec<UiNode> {
    let mut children = Vec::new();
    if let Some(message) = &view.studio.status_banner {
        children.push(chat::banner(message));
    }
    if let Some(extra) = view.extras.iter().find(|s| s.id == view.current) {
        let extra_nodes = chat::shell_slot(host, &extra.slot).await;
        if extra_nodes.is_empty() {
            children.push(section_title(&extra.label, "No content rendered."));
        } else {
            children.extend(extra_nodes);
        }
        return children;
    }
    children.push(match view.current {
        "runtimes" => runtimes_section(view.runtimes),
        "workspaces" => projects_section(view.projects),
        "appearance" => appearance_section(view.studio),
        "permissions" => permissions_section(perms),
        _ => providers_section(view.providers),
    });
    children
}

fn active_tab(studio: &StudioState, extras: &[ExtraSection]) -> String {
    let tab = studio.settings_tab.as_str();
    if SECTIONS.iter().any(|(id, _, _)| *id == tab) || extras.iter().any(|s| s.id == tab) {
        tab.to_owned()
    } else {
        "models".to_owned()
    }
}

fn tab_label(tab: &str, extras: &[ExtraSection]) -> String {
    if let Some(extra) = extras.iter().find(|s| s.id == tab) {
        return extra.label.clone();
    }
    match tab {
        "runtimes" => "Runtimes",
        "workspaces" => "Workspaces",
        "appearance" => "Appearance",
        "permissions" => "Permissions",
        _ => "Models",
    }
    .to_owned()
}

fn top_bar(label: &str, sidebar_open: bool) -> UiNode {
    let mut left = Vec::new();
    if !sidebar_open {
        left.push(UiNode::WindowControls);
    }
    left.push(nodes::row(
        6,
        vec![
            nodes::text("Settings", TextSize::Sm, UiTone::Muted),
            nodes::text("/", TextSize::Sm, UiTone::Muted),
            nodes::bold(label, TextSize::Sm, UiTone::Default),
        ],
    ));
    let back = Action::new("settings-back", "service.ui.shell", "back")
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
    studio: &'a StudioState,
    providers: &'a ProvidersView,
    runtimes: &'a ListRuntimesRes,
    projects: &'a ProjectsView,
    extras: &'a [ExtraSection],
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
    for (id, label, icon) in SECTIONS {
        let badge = match id {
            "models" => Some(if view.providers.state.ready { "Ready" } else { "Setup" }.to_owned()),
            "runtimes" => Some(if view.runtimes.default_runtime_id == "local" {
                "Local".to_owned()
            } else {
                "Cloud".to_owned()
            }),
            "workspaces" => Some(view.projects.projects.len().to_string()),
            "appearance" => Some(if view.studio.theme_mode == "light" {
                "Light".to_owned()
            } else {
                "Dark".to_owned()
            }),
            _ => None,
        };
        items.push(settings_nav_item(id, label, icon, badge, view.current == id));
    }
    for extra in view.extras {
        items.push(settings_nav_item(
            &extra.id,
            &extra.label,
            &extra.icon,
            None,
            view.current == extra.id,
        ));
    }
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
        action_id: "set_settings_tab".to_owned(),
        payload: json!({ "tab": id }),
    }
}

pub(super) fn section_title(title: &str, subtitle: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(title, TextSize::Lg, UiTone::Default),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    )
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

pub(super) fn group_row(children: Vec<UiNode>) -> UiNode {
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

fn appearance_section(studio: &StudioState) -> UiNode {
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
    });
    let dark_mode_row = toggle_setting_row(ToggleRowSpec {
        id: "settings-dark-mode",
        title: "Dark mode",
        subtitle: "Use OLED dark canvas or crisp light appearance.",
        checked: studio.theme_mode != "light",
        service: "service.ui.theme",
        action_id: "toggle_mode",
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
        payload: json!({}),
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
