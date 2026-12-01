use nacho_contracts::providers::ProviderPreset;
use nacho_contracts::ui::{Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::json;

use super::view::{ProvidersView, Summary, ready};
use super::{
    ACTION_CLEAR, ACTION_CLOSE, ACTION_OPEN, ACTION_SAVE, ACTION_SELECT, ACTION_TEST, Notice,
};
use crate::accounts::nodes::{self, Action};
use crate::accounts::{Row, expanded_panel_style, field_group, group, provider_row, section_title};
use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};

pub(crate) fn entry_group(summary: Summary) -> UiNode {
    let subtitle = match (summary.total, summary.connected) {
        (0, _) => "No provider plugins are loaded".to_owned(),
        (total, 0) => format!("None connected · {total} available"),
        (total, connected) => format!("{connected} of {total} connected"),
    };
    let row = Row {
        id: "api-providers".to_owned(),
        icon: "plug".to_owned(),
        title: "API providers".to_owned(),
        badge: None,
        subtitle,
        connected: summary.connected > 0,
        expanded: false,
        action: Some((ACTION_OPEN, json!({}))),
        hint: None,
        dot: (summary.connected > 0).then_some(UiTone::Success),
        panel: None,
    };
    group(
        nodes::bold("API KEYS", TextSize::Xs, UiTone::Muted),
        vec![provider_row(row)],
    )
}

pub(super) fn page(view: &ProvidersView) -> UiNode {
    let mut children = vec![header()];
    if view.state.providers.is_empty() {
        children.push(empty_providers_card());
    } else {
        let (connected, available): (Vec<&ProviderPreset>, Vec<&ProviderPreset>) = view
            .state
            .providers
            .iter()
            .partition(|provider| ready(provider));
        if !connected.is_empty() {
            children.push(provider_group(
                &format!("CONNECTED · {}", connected.len()),
                view,
                &connected,
            ));
        }
        if !available.is_empty() {
            children.push(provider_group("AVAILABLE", view, &available));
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

fn header() -> UiNode {
    let back = Action::new("api-providers-back", SERVICE, ACTION_CLOSE)
        .icon("arrow-left")
        .label("Accounts")
        .tooltip("Back to Accounts")
        .variant(ButtonVariant::Ghost)
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![
            nodes::justify_row(0, Justify::Start, vec![back]),
            section_title(
                "API providers",
                "Connect model providers with an API key or a local endpoint.",
            ),
        ],
    )
}

fn empty_providers_card() -> UiNode {
    UiNode::Card {
        title: Some("No provider plugins".to_owned()),
        tone: UiTone::Warning,
        children: vec![nodes::text(
            "This host has no model provider plugins loaded.",
            TextSize::Sm,
            UiTone::Muted,
        )],
    }
}

fn provider_group(heading: &str, view: &ProvidersView, items: &[&ProviderPreset]) -> UiNode {
    group(
        nodes::bold(heading, TextSize::Xs, UiTone::Muted),
        items
            .iter()
            .map(|provider| provider_row(provider_entry(view, provider)))
            .collect(),
    )
}

fn provider_entry(view: &ProvidersView, provider: &ProviderPreset) -> Row {
    let connected = ready(provider);
    let expanded = view.selected.as_deref() == Some(provider.id.as_str());
    let notice = view
        .notice
        .as_ref()
        .filter(|notice| notice.provider_id == provider.id);
    let panel = expanded.then(|| {
        if connected {
            connected_panel(provider, notice)
        } else {
            connect_panel(provider, notice)
        }
    });
    Row {
        id: format!("provider-{}", provider.id),
        icon: provider
            .icon
            .clone()
            .unwrap_or_else(|| "sparkles".to_owned()),
        title: provider.label.clone(),
        badge: None,
        subtitle: provider_row_subtitle(provider, connected),
        connected,
        expanded,
        action: Some((ACTION_SELECT, json!({ "provider_id": &provider.id }))),
        hint: (!connected).then_some("Connect"),
        dot: connected.then_some(UiTone::Success),
        panel,
    }
}

fn provider_row_subtitle(provider: &ProviderPreset, connected: bool) -> String {
    if !connected {
        return if provider.requires_key {
            "API key required".to_owned()
        } else {
            "Local endpoint".to_owned()
        };
    }
    let mut parts = vec![format!("{} models", provider.models.len())];
    if let Some(masked) = provider.masked_key.as_deref() {
        parts.push(masked.to_owned());
    }
    parts.join(" · ")
}

fn with_notice(mut children: Vec<UiNode>, notice: Option<&Notice>) -> UiNode {
    if let Some(notice) = notice {
        let at = children.len().min(1);
        children.insert(
            at,
            nodes::text(notice.message.as_str(), TextSize::Xs, notice.tone),
        );
    }
    nodes::boxed(expanded_panel_style(), children)
}

fn connected_panel(provider: &ProviderPreset, notice: Option<&Notice>) -> UiNode {
    let mut children = Vec::new();
    if provider.requires_key {
        children.push(update_key_field(provider));
    }
    children.push(custom_endpoint_disclosure(provider));
    children.push(connected_footer(provider));
    with_notice(children, notice)
}

fn connect_panel(provider: &ProviderPreset, notice: Option<&Notice>) -> UiNode {
    let children = if provider.requires_key {
        vec![
            connect_key_field(provider),
            custom_endpoint_disclosure(provider),
        ]
    } else {
        vec![connect_endpoint_field(provider)]
    };
    with_notice(children, notice)
}

fn text_input(
    field_id: &str,
    placeholder: &str,
    value: String,
    icon: &str,
    masked: bool,
) -> UiNode {
    nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: field_id.to_owned(),
            placeholder: placeholder.to_owned(),
            value,
            icon: Some(icon.to_owned()),
            shortcut_hint: None,
            masked,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some(ACTION_SAVE.to_owned()),
        }],
    )
}

pub(super) fn key_field(provider_id: &str) -> String {
    format!("provider_api_key_{provider_id}")
}

pub(super) fn url_field(provider_id: &str) -> String {
    format!("provider_base_url_{provider_id}")
}

fn connect_key_field(provider: &ProviderPreset) -> UiNode {
    let key_field = key_field(&provider.id);
    let url_field = url_field(&provider.id);
    let input = text_input(
        &key_field,
        "Paste API key...",
        String::new(),
        "key-round",
        true,
    );
    let connect = Action::new("provider-save", SERVICE, ACTION_SAVE)
        .icon("plug")
        .label("Connect")
        .variant(ButtonVariant::Primary)
        .payload(json!({ "provider_id": &provider.id }))
        .fields(&[&key_field, &url_field])
        .build();
    field_group(
        "API Key",
        Some("Checked with a short test request".to_owned()),
        nodes::row(8, vec![input, connect]),
    )
}

fn connect_endpoint_field(provider: &ProviderPreset) -> UiNode {
    let url_field = url_field(&provider.id);
    let value = provider
        .base_url_override
        .clone()
        .unwrap_or_else(|| provider.default_base_url.clone());
    let input = text_input(&url_field, &provider.default_base_url, value, "link", false);
    let connect = Action::new("provider-save", SERVICE, ACTION_SAVE)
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
    let key_field = key_field(&provider.id);
    let url_field = url_field(&provider.id);
    let hint = provider
        .masked_key
        .as_deref()
        .map(|masked| format!("Saved · {masked}"));
    let input = text_input(
        &key_field,
        "Enter new API key to replace...",
        String::new(),
        "key-round",
        true,
    );
    let update = Action::new("provider-save", SERVICE, ACTION_SAVE)
        .label("Update")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "provider_id": &provider.id }))
        .fields(&[&key_field, &url_field])
        .build();
    field_group("API Key", hint, nodes::row(8, vec![input, update]))
}

fn custom_endpoint_disclosure(provider: &ProviderPreset) -> UiNode {
    let url_field = url_field(&provider.id);
    let key_field = key_field(&provider.id);
    let input = text_input(
        &url_field,
        &provider.default_base_url,
        provider.base_url_override.clone().unwrap_or_default(),
        "link",
        false,
    );
    let mut row_items = vec![input];
    if ready(provider) {
        row_items.push(
            Action::new("provider-save-url", SERVICE, ACTION_SAVE)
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

fn connected_footer(provider: &ProviderPreset) -> UiNode {
    let test = Action::new("provider-test", SERVICE, ACTION_TEST)
        .icon("zap")
        .label("Test connection")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "provider_id": &provider.id }))
        .build();
    let disconnect = Action::new("provider-clear", SERVICE, ACTION_CLEAR)
        .icon("trash")
        .label("Disconnect")
        .variant(ButtonVariant::Danger)
        .payload(json!({ "provider_id": &provider.id }))
        .build();
    nodes::justify_row(8, Justify::Between, vec![test, disconnect])
}
