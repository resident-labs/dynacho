use nacho_contracts::providers::ProviderPreset;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, DropdownItem, DropdownPin, Justify, MenuDivider,
    NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use super::stubs::chat;
use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};
use super::nodes::{self, Action, Dropdown};
use super::stubs::providers::{self, ProvidersView};

use super::{section_title, settings_group_style};

pub(super) fn providers_section(view: &ProvidersView) -> UiNode {
    let mut children = vec![section_title(
        "Models & Providers",
        "Connect your model providers and choose your default coding model.",
    )];
    if view.state.providers.is_empty() {
        children.push(empty_providers_card());
    } else {
        if view.state.ready && !view.state.active_model.is_empty() {
            children.push(default_model_card(view));
        }
        let connected: Vec<&ProviderPreset> = view
            .state
            .providers
            .iter()
            .filter(|provider| providers::ready(provider))
            .collect();
        let available: Vec<&ProviderPreset> = view
            .state
            .providers
            .iter()
            .filter(|provider| !providers::ready(provider))
            .collect();
        if !connected.is_empty() {
            children.push(provider_group(
                &format!("CONNECTED · {}", connected.len()),
                view,
                &connected,
                true,
            ));
        }
        if !available.is_empty() {
            children.push(provider_group("AVAILABLE", view, &available, false));
        }
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(18),
            ..NodeStyle::default()
        },
        children,
    )
}

fn empty_providers_card() -> UiNode {
    UiNode::Card {
        title: Some("No provider plugins".to_owned()),
        tone: UiTone::Warning,
        children: vec![nodes::text(
            "Enable or load a model provider plugin from Plugins to get started.",
            TextSize::Sm,
            UiTone::Muted,
        )],
    }
}

fn default_model_card(view: &ProvidersView) -> UiNode {
    let label = providers::model_label(&view.state);
    let icon = providers::active_provider_icon(&view.state);
    let picker = Dropdown::new("settings-default-model-dd", label.as_str())
        .icon(icon.as_deref().unwrap_or("sparkles"))
        .variant(ButtonVariant::Secondary)
        .items(chat::model_choice_items(view, "settings-default"))
        .build();
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Default model", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Used for new threads and subagents",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        settings_group_style(),
        vec![nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                align: Some(Align::Center),
                justify: Some(Justify::Between),
                padding_x: Some(16),
                padding_y: Some(14),
                gap: Some(12),
                ..NodeStyle::default()
            },
            vec![copy, picker],
        )],
    )
}

fn provider_group(
    heading: &str,
    view: &ProvidersView,
    items: &[&ProviderPreset],
    connected: bool,
) -> UiNode {
    let mut rows = Vec::new();
    for (idx, provider) in items.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(provider_row(view, provider, connected));
    }
    let label = nodes::boxed(
        NodeStyle {
            padding_x: Some(4),
            ..NodeStyle::default()
        },
        vec![nodes::bold(heading, TextSize::Xs, UiTone::Muted)],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![label, nodes::boxed(settings_group_style(), rows)],
    )
}

fn provider_row(view: &ProvidersView, provider: &ProviderPreset, connected: bool) -> UiNode {
    let expanded = view
        .selected
        .as_ref()
        .is_some_and(|current| current.id == provider.id);
    let is_active = connected && view.state.active_provider_id == provider.id;
    let mut blocks = vec![provider_row_header(
        view, provider, connected, is_active, expanded,
    )];
    if expanded {
        blocks.push(if connected {
            connected_panel(view, provider, is_active)
        } else {
            connect_panel(provider)
        });
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            ..NodeStyle::default()
        },
        blocks,
    )
}

fn provider_icon_tile(provider: &ProviderPreset, connected: bool) -> UiNode {
    let icon_tone = if connected {
        UiTone::Default
    } else {
        UiTone::Muted
    };
    nodes::boxed(
        NodeStyle {
            width: Some(32),
            height: Some(32),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![nodes::icon(
            provider.icon.as_deref().unwrap_or("sparkles"),
            15,
            icon_tone,
        )],
    )
}

fn provider_row_right(connected: bool, expanded: bool) -> UiNode {
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let mut right = Vec::new();
    if connected {
        right.push(UiNode::StatusDot {
            tone: UiTone::Success,
            size: Some(6),
        });
    } else {
        let hint = if expanded { "Cancel" } else { "Connect" };
        right.push(nodes::text(hint, TextSize::Xs, UiTone::Muted));
    }
    right.push(nodes::icon(chevron, 14, UiTone::Muted));
    nodes::row(8, right)
}

fn provider_row_header(
    view: &ProvidersView,
    provider: &ProviderPreset,
    connected: bool,
    is_active: bool,
    expanded: bool,
) -> UiNode {
    let icon_tile = provider_icon_tile(provider, connected);
    let mut title_row = vec![nodes::bold(
        provider.label.as_str(),
        TextSize::Sm,
        UiTone::Default,
    )];
    if is_active {
        title_row.push(nodes::badge("Active", UiTone::Success));
    }
    let subtitle = provider_row_subtitle(view, provider, connected, is_active);
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(8, title_row),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let right = provider_row_right(connected, expanded);
    UiNode::Clickable {
        id: format!("provider-{}", provider.id),
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        active: expanded,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: "set_provider".to_owned(),
        payload: json!({ "provider_id": &provider.id }),
        children: vec![nodes::row(12, vec![icon_tile, info]), right],
        context_menu: Vec::new(),
    }
}

fn provider_row_subtitle(
    view: &ProvidersView,
    provider: &ProviderPreset,
    connected: bool,
    is_active: bool,
) -> String {
    if !connected {
        return if provider.requires_key {
            "API key required".to_owned()
        } else {
            "Local endpoint".to_owned()
        };
    }
    let mut parts = Vec::new();
    if is_active && !view.state.active_model.is_empty() {
        parts.push(
            providers::split_model_display(&view.state.active_model)
                .0
                .to_owned(),
        );
    }
    parts.push(format!("{} models", provider.models.len()));
    if let Some(masked) = provider.masked_key.as_deref() {
        parts.push(masked.to_owned());
    }
    parts.join(" · ")
}

pub(super) fn expanded_panel_style() -> NodeStyle {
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

fn connected_panel(view: &ProvidersView, provider: &ProviderPreset, is_active: bool) -> UiNode {
    let mut children = vec![model_field(view, provider)];
    if provider.requires_key {
        children.push(update_key_field(provider));
    }
    children.push(custom_endpoint_disclosure(provider));
    children.push(connected_footer(provider, is_active));
    nodes::boxed(expanded_panel_style(), children)
}

fn connect_panel(provider: &ProviderPreset) -> UiNode {
    let children = if provider.requires_key {
        vec![
            connect_key_field(provider),
            custom_endpoint_disclosure(provider),
        ]
    } else {
        vec![connect_endpoint_field(provider)]
    };
    nodes::boxed(expanded_panel_style(), children)
}

fn connect_key_field(provider: &ProviderPreset) -> UiNode {
    let key_field = format!("provider_api_key_{}", provider.id);
    let url_field = format!("provider_base_url_{}", provider.id);
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: key_field.clone(),
            placeholder: "Paste API key...".to_owned(),
            value: String::new(),
            icon: Some("key-round".to_owned()),
            shortcut_hint: None,
            masked: true,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some("save_provider".to_owned()),
        }],
    );
    let connect = Action::new("provider-save", SERVICE, "save_provider")
        .icon("plug")
        .label("Connect")
        .variant(ButtonVariant::Primary)
        .payload(json!({ "provider_id": &provider.id }))
        .fields(&[&key_field, &url_field])
        .build();
    field_group(
        "API Key",
        Some("Models load automatically once connected".to_owned()),
        nodes::row(8, vec![input, connect]),
    )
}

fn connect_endpoint_field(provider: &ProviderPreset) -> UiNode {
    let url_field = format!("provider_base_url_{}", provider.id);
    let value = provider
        .base_url_override
        .clone()
        .unwrap_or_else(|| provider.default_base_url.clone());
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: url_field.clone(),
            placeholder: provider.default_base_url.clone(),
            value,
            icon: Some("link".to_owned()),
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some("save_provider".to_owned()),
        }],
    );
    let connect = Action::new("provider-save", SERVICE, "save_provider")
        .icon("plug")
        .label("Connect")
        .variant(ButtonVariant::Primary)
        .payload(json!({ "provider_id": &provider.id }))
        .fields(&[&url_field])
        .build();
    field_group(
        "Endpoint URL",
        Some("Connects and discovers available models".to_owned()),
        nodes::row(8, vec![input, connect]),
    )
}

fn update_key_field(provider: &ProviderPreset) -> UiNode {
    let key_field = format!("provider_api_key_{}", provider.id);
    let url_field = format!("provider_base_url_{}", provider.id);
    let hint = provider
        .masked_key
        .as_deref()
        .map(|masked| format!("Saved · {masked}"));
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: key_field.clone(),
            placeholder: "Enter new API key to replace...".to_owned(),
            value: String::new(),
            icon: Some("key-round".to_owned()),
            shortcut_hint: None,
            masked: true,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some("save_provider".to_owned()),
        }],
    );
    let update = Action::new("provider-save", SERVICE, "save_provider")
        .label("Update")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "provider_id": &provider.id }))
        .fields(&[&key_field, &url_field])
        .build();
    field_group("API Key", hint, nodes::row(8, vec![input, update]))
}

fn custom_endpoint_disclosure(provider: &ProviderPreset) -> UiNode {
    let url_field = format!("provider_base_url_{}", provider.id);
    let key_field = format!("provider_api_key_{}", provider.id);
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: url_field.clone(),
            placeholder: provider.default_base_url.clone(),
            value: provider.base_url_override.clone().unwrap_or_default(),
            icon: Some("link".to_owned()),
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: None,
        }],
    );
    let mut row_items = vec![input];
    if providers::ready(provider) {
        row_items.push(
            Action::new("provider-save-url", SERVICE, "save_provider")
                .label("Save")
                .variant(ButtonVariant::Secondary)
                .payload(json!({ "provider_id": &provider.id }))
                .fields(&[&key_field, &url_field])
                .build(),
        );
    }
    UiNode::Collapsible {
        id: format!("provider-advanced-{}", provider.id),
        title: "Custom endpoint".to_owned(),
        subtitle: None,
        trailing: None,
        icon: Some("link".to_owned()),
        tone: UiTone::Muted,
        default_open: provider.base_url_override.is_some(),
        live: false,
        children: vec![field_group(
            "Base URL",
            Some("Optional".to_owned()),
            nodes::row(8, row_items),
        )],
    }
}

fn connected_footer(provider: &ProviderPreset, is_active: bool) -> UiNode {
    let mut left = Vec::new();
    if !is_active
        && let Some(first_model) = provider.models.first()
    {
        left.push(
            Action::new("provider-set-default", SERVICE, "set_model")
                .icon("check")
                .label("Set as default")
                .variant(ButtonVariant::Primary)
                .payload(json!({ "provider_id": &provider.id, "model": first_model }))
                .build(),
        );
    }
    left.push(
        Action::new("provider-test", SERVICE, "test_provider")
            .icon("zap")
            .label("Test connection")
            .variant(ButtonVariant::Secondary)
            .payload(json!({ "provider_id": &provider.id }))
            .build(),
    );
    let disconnect = Action::new("provider-clear", SERVICE, "clear_provider_key")
        .icon("trash")
        .label("Disconnect")
        .variant(ButtonVariant::Danger)
        .payload(json!({ "provider_id": &provider.id }))
        .build();
    nodes::justify_row(8, Justify::Between, vec![nodes::row(8, left), disconnect])
}

fn field_group(label: &str, hint: Option<String>, control: UiNode) -> UiNode {
    let mut top = vec![nodes::bold(label, TextSize::Xs, UiTone::Default)];
    if let Some(text) = hint {
        top.push(nodes::text(text, TextSize::Xs, UiTone::Muted));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![nodes::justify_row(8, Justify::Between, top), control],
    )
}

fn model_field(view: &ProvidersView, provider: &ProviderPreset) -> UiNode {
    let active_model = if view.state.active_provider_id == provider.id {
        view.state.active_model.as_str()
    } else {
        ""
    };
    let current = if active_model.is_empty() {
        provider
            .models
            .first()
            .map_or("Select a model", String::as_str)
    } else {
        active_model
    };
    let items = provider
        .models
        .iter()
        .map(|model| model_item(view, provider, model, active_model))
        .collect();
    let picker = Dropdown::new("settings-model-dd", current)
        .variant(ButtonVariant::Secondary)
        .items(items)
        .side_panel(chat::reasoning_side_panel(view))
        .build();
    let refresh = Action::new("provider-refresh-models", SERVICE, "refresh_models")
        .icon("refresh-cw")
        .label(&format!("Refresh ({})", provider.models.len()))
        .variant(ButtonVariant::Ghost)
        .payload(json!({ "provider_id": &provider.id }))
        .build();
    let top = nodes::justify_row(
        8,
        Justify::Between,
        vec![nodes::bold("Model", TextSize::Xs, UiTone::Default), refresh],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![top, picker],
    )
}

fn model_item(
    view: &ProvidersView,
    provider: &ProviderPreset,
    model: &str,
    active_model: &str,
) -> DropdownItem {
    let (label, vendor) = providers::split_model_display(model);
    let pinned = providers::is_pinned(&view.pinned, &provider.id, model);
    let payload = json!({ "provider_id": &provider.id, "model": model });
    DropdownItem {
        id: format!("settings-model-{}-{model}", provider.id),
        label: label.to_owned(),
        subtitle: None,
        icon: provider.icon.clone(),
        badge: vendor.map(str::to_owned),
        group: Some(provider.label.clone()),
        group_icon: provider.icon.clone(),
        divider: MenuDivider::None,
        active: model == active_model,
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
}

