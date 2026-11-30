use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::runtime::RuntimeReadiness;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, DropdownItem, DropdownPin, DropdownSidePanel, Justify, MenuDivider,
    MenuPlacement, NodeStyle, TextSize, UiNode, UiTone,
};
use serde_json::json;

use super::nodes::{self, Action, Dropdown};
use super::stubs::projects::ProjectsView;
use super::stubs::providers::{self, ProvidersView};
use super::stubs::runtime::{self, RuntimeView};
use crate::manifest::{ID, SERVICE};

pub(super) fn hero(runtimes: &RuntimeView, providers: &ProvidersView, projects: &ProjectsView) -> UiNode {
    let headline = match &projects.active {
        Some(project) => format!("What should we build in {}?", project.name),
        None => "What should we build?".to_owned(),
    };
    let subtitle = hero_subtitle(runtimes, providers, projects);
    let heading = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            align: Some(Align::Center),
            gap: Some(8),
            padding_y: Some(6),
            ..NodeStyle::default()
        },
        vec![
            nodes::avatar(34),
            nodes::bold(headline, TextSize::Xl, UiTone::Default),
            nodes::text(subtitle, TextSize::Sm, UiTone::Muted),
        ],
    );
    let surface = composer_surface(ComposerData {
        runtimes,
        providers,
        projects,
        running: false,
    });
    let columns = vec![heading, surface, starters()];
    let inner = nodes::centered(720, 18, columns);
    let mut style = NodeStyle {
        flex_grow: Some(1),
        align: Some(Align::Center),
        justify: Some(Justify::Center),
        padding_x: Some(28),
        ..NodeStyle::default()
    };
    style.animation = Some(nodes::fade_in());
    nodes::boxed(style, vec![inner])
}

fn hero_subtitle(
    runtimes: &RuntimeView,
    providers: &ProvidersView,
    projects: &ProjectsView,
) -> String {
    if !providers.state.ready {
        return "Connect a model provider in Settings to start coding.".to_owned();
    }
    match projects
        .active
        .as_ref()
        .and_then(|p| p.git_branch.as_deref())
    {
        Some(branch) => format!("Running on {} · branch {branch}", runtimes.active.label),
        None => format!("Running on {}", runtimes.active.label),
    }
}

pub(super) struct ComposerData<'a> {
    pub(super) runtimes: &'a RuntimeView,
    pub(super) providers: &'a ProvidersView,
    pub(super) projects: &'a ProjectsView,
    pub(super) running: bool,
}

pub(super) fn composer_surface(data: ComposerData<'_>) -> UiNode {
    let supports_attachments = data.providers.state.active_supports_vision;
    let attachment_hint = if !data.providers.state.ready {
        Some("Connect a vision-capable model to attach images".to_owned())
    } else if supports_attachments {
        Some("Attach images (or paste / drop)".to_owned())
    } else {
        let model = providers::split_model_display(&data.providers.state.active_model).0;
        Some(format!("{model} does not support image attachments"))
    };
    let placeholder = if data.running {
        "Send a follow-up to steer the current turn..."
    } else {
        "Ask anything, @ to mention files, / for commands"
    };
    let card = UiNode::Composer {
        field_id: "prompt".to_owned(),
        placeholder: placeholder.to_owned(),
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "send_prompt".to_owned(),
        supports_attachments,
        attachment_hint,
        bottom_left: composer_left(data.providers),
        bottom_right: composer_right(data.running),
    };
    let strip = context_strip(data.runtimes, data.providers, data.projects);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![card, strip],
    )
}

fn composer_left(providers: &ProvidersView) -> Vec<UiNode> {
    let label = providers::model_label(&providers.state);
    let icon = providers::active_provider_icon(&providers.state);
    let model = Dropdown::new("composer-model-dd", label.as_str())
        .icon(icon.as_deref().unwrap_or("sparkles"))
        .placement(MenuPlacement::Top)
        .items(model_items(providers))
        .side_panel(reasoning_side_panel(providers))
        .build();
    vec![model]
}

fn composer_right(running: bool) -> Vec<UiNode> {
    let send = Action::new("conv-send", SERVICE, "send_prompt")
        .icon("arrow-up")
        .tooltip(if running {
            "Queue follow-up (Enter)"
        } else {
            "Send message (Enter)"
        })
        .variant(ButtonVariant::CircleSend)
        .fields(&["prompt"])
        .build();
    if !running {
        return vec![send];
    }
    let stop = Action::new("conv-stop", SERVICE, "stop_turn")
        .icon("square")
        .tooltip("Stop generating")
        .variant(ButtonVariant::CircleStop)
        .build();
    vec![stop, send]
}

pub(super) fn context_strip(
    runtimes: &RuntimeView,
    providers: &ProvidersView,
    projects: &ProjectsView,
) -> UiNode {
    let mut left = vec![
        Dropdown::new("composer-runtime-dd", runtimes.active.label.as_str())
            .icon(runtime::icon(&runtimes.active))
            .placement(MenuPlacement::Top)
            .items(runtime_items(runtimes))
            .build(),
    ];
    if !projects.projects.is_empty() {
        let label = projects
            .active
            .as_ref()
            .map_or("Workspace", |project| project.name.as_str());
        left.push(
            Dropdown::new("composer-project-dd", label)
                .icon("folder")
                .placement(MenuPlacement::Top)
                .items(project_items(projects))
                .build(),
        );
    }
    if let Some(branch) = projects
        .active
        .as_ref()
        .and_then(|project| project.git_branch.as_deref())
    {
        left.push(nodes::row(
            5,
            vec![
                nodes::icon("git-branch", 12, UiTone::Muted),
                nodes::text(branch, TextSize::Xs, UiTone::Muted),
            ],
        ));
    }
    let right = context_strip_right(runtimes, providers);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            padding_x: Some(4),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![nodes::row(4, left), right],
    )
}

fn context_strip_right(runtimes: &RuntimeView, providers: &ProvidersView) -> UiNode {
    if !providers.state.ready {
        return Action::new("setup-models", "service.ui.shell", "set_view")
            .icon("key-round")
            .label("Connect model")
            .variant(ButtonVariant::Secondary)
            .payload(json!({ "view": "settings" }))
            .build();
    }
    if runtimes.active.readiness != RuntimeReadiness::Ready
        && let Some(action) = runtimes.active.connect_action.as_deref()
    {
        let label = format!("Connect {}", runtimes.active.label);
        return Action::new(
            &format!("runtime-connect-{}", runtimes.active.id),
            &runtimes.active.service,
            action,
        )
        .plugin_id(&runtimes.active.plugin_id)
        .icon(runtime::icon(&runtimes.active))
        .label(&label)
        .variant(ButtonVariant::Ghost)
        .disabled(runtimes.active.readiness == RuntimeReadiness::SettingUp)
        .build();
    }
    nodes::text("Enter to send", TextSize::Xs, UiTone::Muted)
}

fn runtime_items(runtimes: &RuntimeView) -> Vec<DropdownItem> {
    runtimes
        .list
        .runtimes
        .iter()
        .map(|target| DropdownItem {
            id: format!("composer-runtime-{}", target.id),
            label: target.label.clone(),
            subtitle: Some(target.description.clone()),
            icon: Some(runtime::icon(target).to_owned()),
            badge: None,
            group: None,
            group_icon: None,
            divider: MenuDivider::None,
            active: target.id == runtimes.active.id,
            disabled: false,
            tone: UiTone::Default,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "set_runtime".to_owned(),
            payload: json!({ "runtime_id": &target.id }),
            pin: None,
        })
        .collect()
}

fn project_items(projects: &ProjectsView) -> Vec<DropdownItem> {
    let mut items: Vec<DropdownItem> = projects
        .projects
        .iter()
        .map(|project| DropdownItem {
            id: format!("composer-project-{}", project.id),
            label: project.name.clone(),
            subtitle: Some(project.root_path.clone()),
            icon: Some("folder".to_owned()),
            badge: project.git_branch.clone(),
            group: None,
            group_icon: None,
            divider: MenuDivider::None,
            active: Some(&project.id) == projects.active.as_ref().map(|item| &item.id),
            disabled: false,
            tone: UiTone::Default,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "set_project".to_owned(),
            payload: json!({ "project_id": &project.id }),
            pin: None,
        })
        .collect();
    items.push(DropdownItem {
        id: "composer-project-manage".to_owned(),
        label: "Manage workspaces...".to_owned(),
        subtitle: None,
        icon: Some("sliders-horizontal".to_owned()),
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::Before,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_view".to_owned(),
        payload: json!({ "view": "settings" }),
        pin: None,
    });
    items
}

pub(crate) fn model_choice_items(providers: &ProvidersView, prefix: &str) -> Vec<DropdownItem> {
    providers::choices(&providers.state)
        .into_iter()
        .map(|choice| {
            let (short, vendor) = providers::split_model_display(&choice.model);
            let icon = choice
                .provider_icon
                .clone()
                .or_else(|| Some("sparkles".to_owned()));
            let pinned = providers::is_pinned(&providers.pinned, &choice.provider_id, &choice.model);
            let payload = json!({
                "provider_id": &choice.provider_id,
                "model": &choice.model
            });
            DropdownItem {
                id: format!("{prefix}-{}-{}", choice.provider_id, choice.model),
                label: short.to_owned(),
                subtitle: None,
                icon: icon.clone(),
                badge: vendor.map(str::to_owned),
                group: Some(choice.provider_label),
                group_icon: icon,
                divider: MenuDivider::None,
                active: choice.provider_id == providers.state.active_provider_id
                    && choice.model == providers.state.active_model,
                disabled: false,
                tone: UiTone::Default,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                action_id: "set_model".to_owned(),
                payload: payload.clone(),
                pin: Some(DropdownPin {
                    pinned,
                    action_id: "toggle_pin_model".to_owned(),
                    payload,
                }),
            }
        })
        .collect()
}

fn model_items(providers: &ProvidersView) -> Vec<DropdownItem> {
    let mut items = model_choice_items(providers, "composer-model");
    items.push(DropdownItem {
        id: "composer-model-configure".to_owned(),
        label: "Configure models...".to_owned(),
        subtitle: None,
        icon: Some("sliders-horizontal".to_owned()),
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::Before,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: "service.ui.shell".to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_view".to_owned(),
        payload: json!({ "view": "settings" }),
        pin: None,
    });
    items
}

pub(crate) fn reasoning_side_panel(providers: &ProvidersView) -> Option<DropdownSidePanel> {
    let supported = &providers.state.active_reasoning_levels;
    if supported.is_empty() {
        return None;
    }
    let active = providers.state.active_reasoning_effort;
    let subtitle = (!providers.state.active_model.is_empty())
        .then(|| providers::split_model_display(&providers.state.active_model).0.to_owned());
    let mut items = vec![reasoning_item(None, "auto", active)];
    for &effort in supported {
        items.push(reasoning_item(Some(effort), reasoning_key(effort), active));
    }
    Some(DropdownSidePanel {
        title: "Reasoning".to_owned(),
        subtitle,
        items,
    })
}

fn reasoning_key(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "off",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Extra => "extra",
    }
}

fn reasoning_item(
    effort: Option<ReasoningEffort>,
    key: &str,
    active: Option<ReasoningEffort>,
) -> DropdownItem {
    DropdownItem {
        id: format!("reasoning-level-{key}"),
        label: providers::reasoning_label(effort).to_owned(),
        subtitle: None,
        icon: None,
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active: active == effort,
        disabled: false,
        tone: UiTone::Default,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_reasoning".to_owned(),
        payload: json!({ "reasoning_effort": effort }),
        pin: None,
    }
}

pub(super) fn starters() -> UiNode {
    let entries = [
        (
            "starter-git",
            "git-branch",
            "Inspect changes",
            "Inspect this workspace structure, git branch, and recent changes, then summarize what this project does.",
        ),
        (
            "starter-arch",
            "layers",
            "Map architecture",
            "Explore the key source files in this workspace and give me a concise architectural overview.",
        ),
        (
            "starter-tests",
            "terminal",
            "Run test suite",
            "Run the project's test or check suite using run_command and report the results.",
        ),
    ];
    let chips = entries
        .iter()
        .map(|(id, icon, label, prompt)| {
            Action::new(id, SERVICE, "send_quick_prompt")
                .icon(icon)
                .label(label)
                .variant(ButtonVariant::Secondary)
                .payload(json!({ "prompt": prompt }))
                .build()
        })
        .collect();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::Center),
            align: Some(Align::Center),
            gap: Some(8),
            padding_y: Some(4),
            ..NodeStyle::default()
        },
        chips,
    )
}

