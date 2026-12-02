use dyna_ui_nodes::{self as nodes, Action, Dropdown, MenuItem, section_title};
use nacho_contracts::runtime::{
    ListRuntimesRes, RuntimeAuthPrompt, RuntimeDeployPlan, RuntimeDeployResource,
    RuntimeDeployedResource, RuntimeDeploymentInventory, RuntimeReadiness, RuntimeTarget,
    SetDefaultRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiActionRes,
    UiNode, UiTone,
};
use serde_json::{Value, json};

use crate::api::{emit_selection_updated, invalid_action, required_str};
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, SERVICE};

use super::settings_group_style;

pub(crate) const ACTION_SET_DEFAULT: &str = "ui.set_default_runtime";

const DEFAULT_ID: &str = "local";
const DEFAULT_ICON: &str = "laptop";
const HIDDEN_RUNTIME_IDS: [&str; 1] = ["agent-cli"];

pub(crate) async fn list<H: Host + ?Sized>(host: &H) -> ListRuntimesRes {
    match call_json::<_, _, ListRuntimesRes>(host, services::RUNTIMES, "list", &Value::Null).await {
        Ok(list) => normalize(list),
        Err(_) => fallback_list(),
    }
}

pub(crate) async fn set_default<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Some(runtime_id) = required_str(payload, "runtime_id") else {
        return Ok(invalid_action("runtime_id is required"));
    };
    let req = SetDefaultRuntimeReq {
        runtime_id: runtime_id.clone(),
    };
    let _ = call_json::<_, _, Value>(host, services::RUNTIMES, "set_default", &req).await?;
    emit_selection_updated(host).await;
    Ok(UiActionRes {
        ok: true,
        message: None,
        data: json!({ "runtime_id": runtime_id }),
    })
}

pub(crate) fn picker_dropdown(
    id: &str,
    selected: Option<&str>,
    list: &ListRuntimesRes,
    action_id: &str,
    base_payload: Value,
) -> UiNode {
    let default_name = list
        .runtimes
        .iter()
        .find(|rt| rt.id == list.default_runtime_id)
        .map_or(list.default_runtime_id.as_str(), |rt| rt.label.as_str());
    let default_label = format!("Default ({default_name})");
    let chosen = selected.map(str::trim).filter(|rt| !rt.is_empty());
    let trigger_label = match chosen {
        None => default_label.clone(),
        Some(rt_id) => list
            .runtimes
            .iter()
            .find(|rt| rt.id == rt_id)
            .map_or_else(|| rt_id.to_owned(), |rt| rt.label.clone()),
    };
    let mut items = Vec::new();
    let mut default_item = MenuItem::new(
        format!("{id}.default"),
        default_label,
        ID,
        SERVICE,
        action_id,
    )
    .payload(with_runtime(&base_payload, None))
    .build();
    default_item.active = chosen.is_none();
    items.push(default_item);
    for target in list
        .runtimes
        .iter()
        .filter(|rt| rt.readiness == RuntimeReadiness::Ready)
    {
        let mut item = MenuItem::new(
            format!("{id}.{}", target.id),
            target.label.as_str(),
            ID,
            SERVICE,
            action_id,
        )
        .payload(with_runtime(&base_payload, Some(&target.id)))
        .build();
        item.active = chosen == Some(target.id.as_str());
        items.push(item);
    }
    Dropdown::new(id, &trigger_label).items(items).build()
}

fn with_runtime(base: &Value, runtime: Option<&str>) -> Value {
    let mut map = base.as_object().cloned().unwrap_or_default();
    map.insert(
        "runtime".to_owned(),
        runtime.map_or(Value::Null, |rt| Value::String(rt.to_owned())),
    );
    Value::Object(map)
}

pub(crate) fn section(list: &ListRuntimesRes) -> UiNode {
    let mut rows = Vec::new();
    for (idx, target) in list.runtimes.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(runtime_row(target, list.default_runtime_id.as_str()));
    }
    let group = nodes::boxed(settings_group_style(), rows);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(16),
            ..NodeStyle::default()
        },
        vec![
            section_title(
                "Execution Runtimes",
                "Choose where new sessions execute by default. Any runtime plugin can register a host here.",
            ),
            group,
        ],
    )
}

fn default_target() -> RuntimeTarget {
    RuntimeTarget {
        id: DEFAULT_ID.to_owned(),
        plugin_id: "nacho.runtime.local".to_owned(),
        service: "service.runtime.local".to_owned(),
        label: "This machine".to_owned(),
        icon: DEFAULT_ICON.to_owned(),
        description: "Run directly on this machine with direct files, shell, and Git".to_owned(),
        priority: 0,
        readiness: RuntimeReadiness::Ready,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

fn fallback_list() -> ListRuntimesRes {
    ListRuntimesRes {
        runtimes: vec![default_target()],
        default_runtime_id: DEFAULT_ID.to_owned(),
    }
}

fn normalize(mut list: ListRuntimesRes) -> ListRuntimesRes {
    list.runtimes
        .retain(|target| !HIDDEN_RUNTIME_IDS.contains(&target.id.as_str()));
    if list.runtimes.is_empty() {
        list.runtimes.push(default_target());
    }
    if list.default_runtime_id.is_empty()
        || !list
            .runtimes
            .iter()
            .any(|target| target.id == list.default_runtime_id)
    {
        list.default_runtime_id = list
            .runtimes
            .first()
            .map_or_else(|| DEFAULT_ID.to_owned(), |target| target.id.clone());
    }
    list
}

fn runtime_icon(target: &RuntimeTarget) -> &str {
    if target.icon.is_empty() {
        DEFAULT_ICON
    } else {
        target.icon.as_str()
    }
}

fn expanded_panel_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Vertical,
        gap: Some(14),
        padding_x: Some(16),
        padding_y: Some(16),
        bg: Some(SurfaceBg::Code),
        border: Some(BorderSide::Top),
        animation: Some(nodes::slide_up()),
        ..NodeStyle::default()
    }
}

fn runtime_row(target: &RuntimeTarget, default_id: &str) -> UiNode {
    let detail = runtime_description(target);
    let title_items = vec![
        UiNode::StatusDot {
            tone: runtime_tone(target),
            size: Some(6),
        },
        nodes::icon(runtime_icon(target), 14, UiTone::Muted),
        nodes::bold(target.label.as_str(), TextSize::Sm, UiTone::Default),
    ];
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(4),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(6, title_items),
            nodes::text(detail, TextSize::Xs, UiTone::Muted),
        ],
    );
    let action = runtime_action(target, default_id);
    let header = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(14),
            ..NodeStyle::default()
        },
        vec![info, action],
    );
    let mut blocks = vec![header];
    if let Some(prompt) = target.auth_prompt.as_ref() {
        blocks.push(runtime_auth_prompt_panel(target, prompt));
    } else if let Some(plan) = target.deploy_plan.as_ref() {
        blocks.push(runtime_deploy_plan_panel(target, plan));
    } else if target.readiness == RuntimeReadiness::Ready
        && let Some(inventory) = target.inventory.as_ref()
    {
        blocks.push(runtime_inventory_panel(target, inventory));
    }
    if blocks.len() == 1 {
        return blocks.remove(0);
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            ..NodeStyle::default()
        },
        blocks,
    )
}

fn runtime_auth_prompt_panel(target: &RuntimeTarget, prompt: &RuntimeAuthPrompt) -> UiNode {
    let field_id = format!("runtime-auth-callback-{}", target.id);
    let link = if is_safe_auth_url(&prompt.auth_url) {
        UiNode::Markdown {
            id: format!("runtime-auth-link-{}", target.id),
            content: format!("[Open sign-in page](<{}>)", prompt.auth_url),
            stream_smooth: false,
        }
    } else {
        nodes::text(prompt.auth_url.as_str(), TextSize::Xs, UiTone::Muted)
    };
    let copy = Action::new(
        &target.plugin_id,
        &format!("runtime-auth-copy-{}", target.id),
        "client.clipboard",
        "copy",
    )
    .icon("copy")
    .label("Copy link")
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "text": &prompt.auth_url }))
    .build();
    let mut children = vec![
        nodes::bold(prompt.title.as_str(), TextSize::Sm, UiTone::Default),
        nodes::text(prompt.instructions.as_str(), TextSize::Xs, UiTone::Muted),
        nodes::justify_row(10, Justify::Between, vec![link, copy]),
    ];
    if let Some(error) = prompt.error.as_deref().filter(|s| !s.trim().is_empty()) {
        children.push(nodes::text(error, TextSize::Xs, UiTone::Danger));
    }
    children.push(auth_callback_input(target, prompt, &field_id));
    children.push(auth_prompt_actions(target, prompt, &field_id));
    nodes::boxed(expanded_panel_style(), children)
}

fn is_safe_auth_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(":/") else {
        return false;
    };
    scheme == "https"
        && rest.starts_with('/')
        && !url
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '(' | ')'))
}

fn auth_callback_input(
    target: &RuntimeTarget,
    prompt: &RuntimeAuthPrompt,
    field_id: &str,
) -> UiNode {
    UiNode::TextInput {
        field_id: field_id.to_owned(),
        placeholder: prompt
            .callback_placeholder
            .clone()
            .unwrap_or_else(|| "Paste redirect URL".to_owned()),
        value: String::new(),
        icon: Some("link".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: target.service.clone(),
        plugin_id: target.plugin_id.clone(),
        submit_action: Some(prompt.submit_action.clone()),
    }
}

fn auth_prompt_actions(
    target: &RuntimeTarget,
    prompt: &RuntimeAuthPrompt,
    field_id: &str,
) -> UiNode {
    let mut buttons = vec![
        Action::new(
            &target.plugin_id,
            &format!("runtime-auth-submit-{}", target.id),
            &target.service,
            &prompt.submit_action,
        )
        .icon("check")
        .label(&prompt.submit_label)
        .variant(ButtonVariant::Primary)
        .fields([field_id])
        .build(),
    ];
    if let Some(cancel) = prompt.cancel_action.as_deref() {
        buttons.push(
            Action::new(
                &target.plugin_id,
                &format!("runtime-auth-cancel-{}", target.id),
                &target.service,
                cancel,
            )
            .label("Cancel")
            .variant(ButtonVariant::Ghost)
            .build(),
        );
    }
    nodes::row(8, buttons)
}

fn runtime_deploy_plan_panel(target: &RuntimeTarget, plan: &RuntimeDeployPlan) -> UiNode {
    let mut children = vec![
        nodes::bold(plan.title.as_str(), TextSize::Sm, UiTone::Default),
        nodes::text(plan.summary.as_str(), TextSize::Xs, UiTone::Muted),
    ];
    if !plan.resources.is_empty() {
        let rows = plan
            .resources
            .iter()
            .map(deploy_resource_row)
            .collect::<Vec<_>>();
        children.push(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(6),
                padding_x: Some(12),
                padding_y: Some(10),
                radius: Some(8),
                bg: Some(SurfaceBg::Card),
                border: Some(BorderSide::All),
                ..NodeStyle::default()
            },
            rows,
        ));
    }
    for note in &plan.cost_notes {
        children.push(nodes::row(
            6,
            vec![
                nodes::icon("info", 12, UiTone::Muted),
                nodes::text(note.as_str(), TextSize::Xs, UiTone::Muted),
            ],
        ));
    }
    children.push(deploy_plan_actions(target, plan));
    nodes::boxed(expanded_panel_style(), children)
}

fn deploy_resource_row(res: &RuntimeDeployResource) -> UiNode {
    let left = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(
                6,
                vec![
                    nodes::badge(res.kind.as_str(), UiTone::Muted),
                    nodes::bold(res.name.as_str(), TextSize::Xs, UiTone::Default),
                ],
            ),
            nodes::text(res.spec.as_str(), TextSize::Xs, UiTone::Muted),
        ],
    );
    nodes::justify_row(
        10,
        Justify::Between,
        vec![
            left,
            nodes::text(res.cost_estimate.as_str(), TextSize::Xs, UiTone::Default),
        ],
    )
}

fn deploy_plan_actions(target: &RuntimeTarget, plan: &RuntimeDeployPlan) -> UiNode {
    let mut buttons = vec![
        Action::new(
            &target.plugin_id,
            &format!("runtime-confirm-deploy-{}", target.id),
            &target.service,
            &plan.confirm_action,
        )
        .icon("check")
        .label(&plan.confirm_label)
        .variant(ButtonVariant::Primary)
        .disabled(target.readiness == RuntimeReadiness::SettingUp)
        .build(),
    ];
    if let Some(cancel) = plan.cancel_action.as_deref() {
        buttons.push(
            Action::new(
                &target.plugin_id,
                &format!("runtime-cancel-deploy-{}", target.id),
                &target.service,
                cancel,
            )
            .label("Cancel")
            .variant(ButtonVariant::Ghost)
            .build(),
        );
    }
    nodes::row(8, buttons)
}

fn runtime_inventory_panel(
    target: &RuntimeTarget,
    inventory: &RuntimeDeploymentInventory,
) -> UiNode {
    let mut children = vec![inventory_summary_row(target, inventory)];
    if let Some(endpoint) = inventory.endpoint.as_deref().filter(|s| !s.is_empty()) {
        children.push(nodes::row(
            6,
            vec![
                nodes::icon("globe", 12, UiTone::Muted),
                nodes::text(endpoint, TextSize::Xs, UiTone::Muted),
            ],
        ));
    }
    if !inventory.resources.is_empty() {
        let rows = inventory
            .resources
            .iter()
            .map(deployed_resource_row)
            .collect::<Vec<_>>();
        children.push(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(6),
                padding_x: Some(12),
                padding_y: Some(10),
                radius: Some(8),
                bg: Some(SurfaceBg::Card),
                border: Some(BorderSide::All),
                ..NodeStyle::default()
            },
            rows,
        ));
    }
    if let Some(note) = inventory.note.as_deref().filter(|s| !s.is_empty()) {
        children.push(nodes::text(note, TextSize::Xs, UiTone::Muted));
    }
    nodes::boxed(expanded_panel_style(), children)
}

fn inventory_summary_row(
    target: &RuntimeTarget,
    inventory: &RuntimeDeploymentInventory,
) -> UiNode {
    let active_tone = if inventory.active_instances > 0 {
        UiTone::Success
    } else {
        UiTone::Muted
    };
    let stats = nodes::row(
        8,
        vec![
            nodes::bold("Deployed resources", TextSize::Xs, UiTone::Default),
            nodes::badge(
                format!("{} active", inventory.active_instances),
                active_tone,
            ),
            nodes::badge(
                format!("{} standby", inventory.standby_instances),
                UiTone::Muted,
            ),
        ],
    );
    let mut actions = Vec::new();
    if let Some(sleep_action) = inventory.sleep_all_action.as_deref()
        && inventory.active_instances > 0
    {
        actions.push(
            Action::new(
                &target.plugin_id,
                &format!("runtime-sleep-all-{}", target.id),
                &target.service,
                sleep_action,
            )
            .icon("moon")
            .label("Sleep active")
            .variant(ButtonVariant::Ghost)
            .build(),
        );
    }
    if let Some(refresh) = inventory.refresh_action.as_deref() {
        actions.push(
            Action::new(
                &target.plugin_id,
                &format!("runtime-refresh-{}", target.id),
                &target.service,
                refresh,
            )
            .icon("refresh-cw")
            .label("Refresh")
            .variant(ButtonVariant::Ghost)
            .build(),
        );
    }
    nodes::justify_row(8, Justify::Between, vec![stats, nodes::row(4, actions)])
}

fn deployed_resource_row(res: &RuntimeDeployedResource) -> UiNode {
    let tone = parse_tone(&res.tone);
    let mut info = vec![nodes::row(
        6,
        vec![
            UiNode::StatusDot {
                tone,
                size: Some(6),
            },
            nodes::badge(res.kind.as_str(), UiTone::Muted),
            nodes::bold(res.name.as_str(), TextSize::Xs, UiTone::Default),
        ],
    )];
    if let Some(detail) = res.detail.as_deref().filter(|s| !s.is_empty()) {
        info.push(nodes::text(detail, TextSize::Xs, UiTone::Muted));
    }
    let left = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        info,
    );
    nodes::justify_row(
        10,
        Justify::Between,
        vec![left, nodes::text(res.status.as_str(), TextSize::Xs, tone)],
    )
}

fn parse_tone(name: &str) -> UiTone {
    match name {
        "success" => UiTone::Success,
        "warning" => UiTone::Warning,
        "danger" => UiTone::Danger,
        "accent" => UiTone::Accent,
        _ => UiTone::Muted,
    }
}

fn runtime_description(target: &RuntimeTarget) -> String {
    match target
        .status_detail
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        Some(detail) if !target.description.is_empty() => {
            format!("{detail} · {}", target.description)
        }
        Some(detail) => detail.to_owned(),
        None => target.description.clone(),
    }
}

fn runtime_tone(target: &RuntimeTarget) -> UiTone {
    match target.readiness {
        RuntimeReadiness::Ready => UiTone::Success,
        RuntimeReadiness::Error => UiTone::Danger,
        RuntimeReadiness::NeedsAuth | RuntimeReadiness::SettingUp => UiTone::Warning,
    }
}

fn runtime_action(target: &RuntimeTarget, default_id: &str) -> UiNode {
    if target.readiness != RuntimeReadiness::Ready && target.auth_prompt.is_some() {
        return nodes::badge("Waiting for sign-in", UiTone::Warning);
    }
    if target.readiness != RuntimeReadiness::Ready && target.deploy_plan.is_some() {
        return nodes::badge("Reviewing plan", UiTone::Accent);
    }
    if target.readiness != RuntimeReadiness::Ready
        && let Some(action) = target.connect_action.as_deref()
    {
        let label = target.connect_label.as_deref().unwrap_or("Connect");
        return Action::new(
            &target.plugin_id,
            &format!("runtime-connect-{}", target.id),
            &target.service,
            action,
        )
        .icon(runtime_icon(target))
        .label(label)
        .variant(ButtonVariant::Primary)
        .disabled(target.readiness == RuntimeReadiness::SettingUp)
        .build();
    }
    let primary = if target.id == default_id {
        nodes::badge("Default", UiTone::Accent)
    } else {
        Action::new(
            ID,
            &format!("runtime-default-{}", target.id),
            SERVICE,
            ACTION_SET_DEFAULT,
        )
        .label("Use as default")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "runtime_id": &target.id }))
        .build()
    };
    if target.readiness == RuntimeReadiness::Ready
        && let Some(action) = target.disconnect_action.as_deref()
    {
        let disconnect = Action::new(
            &target.plugin_id,
            &format!("runtime-disconnect-{}", target.id),
            &target.service,
            action,
        )
        .icon("log-out")
        .label("Disconnect")
        .variant(ButtonVariant::Danger)
        .build();
        return nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                align: Some(Align::End),
                gap: Some(6),
                ..NodeStyle::default()
            },
            vec![primary, disconnect],
        );
    }
    primary
}
