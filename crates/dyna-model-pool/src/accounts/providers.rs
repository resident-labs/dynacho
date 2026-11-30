use nacho_contracts::providers::ProviderPreset;
use nacho_contracts::ui::{Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone};
use serde_json::json;

use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};
use super::nodes;
use super::stubs::providers::{self, ProvidersView};

use super::{section_title, settings_group_style};

pub(super) fn providers_section(view: &ProvidersView) -> UiNode {
    let mut children = vec![section_title(
        "Models & Providers",
        "Connect your model providers and choose your default coding model.",
    )];
    {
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
    let blocks = vec![provider_row_header(
        view, provider, connected, is_active, expanded,
    )];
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

