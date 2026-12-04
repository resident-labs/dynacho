use std::collections::BTreeMap;

use dyna_ui_nodes as nodes;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeColors, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};

use super::browse::{color_pill, colored_icon_tile};
use super::model::{CatalogBundle, PluginsViewState};

pub(super) fn matches_bundle(bundle: &CatalogBundle, view: &PluginsViewState) -> bool {
    let cat = view.category.trim();
    if !cat.is_empty() && cat != "all" && cat != "bundles" && bundle.category != cat {
        return false;
    }
    let query = view.query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    bundle.id.to_ascii_lowercase().contains(&query)
        || bundle.name.to_ascii_lowercase().contains(&query)
        || bundle.summary.to_ascii_lowercase().contains(&query)
        || bundle
            .plugins
            .iter()
            .any(|id| id.to_ascii_lowercase().contains(&query))
}

pub(super) fn section(
    items: &[&CatalogBundle],
    installed: &BTreeMap<String, String>,
) -> UiNode {
    let header = nodes::row(
        8,
        vec![
            nodes::bold("Bundles", TextSize::Sm, UiTone::Default),
            nodes::badge(format!("{}", items.len()), UiTone::Muted),
        ],
    );
    let grid = UiNode::Grid {
        columns: 2,
        gap: 12,
        children: items
            .iter()
            .map(|bundle| bundle_card(bundle, installed))
            .collect(),
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![header, grid],
    )
}

fn bundle_card(bundle: &CatalogBundle, installed: &BTreeMap<String, String>) -> UiNode {
    let summary = if bundle.summary.trim().is_empty() {
        bundle.id.clone()
    } else {
        bundle.summary.clone()
    };
    let installed_count = bundle
        .plugins
        .iter()
        .filter(|id| installed.contains_key(id.as_str()))
        .count();
    let foot = bundle_footer(bundle, installed_count);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(11),
            padding_x: Some(15),
            padding_y: Some(14),
            radius: Some(14),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            full_height: true,
            colors: Some(NodeColors {
                bg: None,
                border: Some("#818cf855".to_owned()),
                hover_bg: Some("#6366f114".to_owned()),
                hover_border: Some("#a5b4fc".to_owned()),
                text: None,
                hover_text: None,
            }),
            ..NodeStyle::default()
        },
        vec![
            bundle_card_head(bundle),
            nodes::text(summary, TextSize::Xs, UiTone::Muted),
            UiNode::RichText {
                value: format_members(&bundle.plugins),
                size: TextSize::Xs,
                tone: UiTone::Muted,
                bold: false,
                mono: true,
                color: None,
                size_px: Some(11),
                weight: None,
            },
            UiNode::Spacer,
            foot,
        ],
    )
}

fn bundle_card_head(bundle: &CatalogBundle) -> UiNode {
    let count_pill = format!("{} plugins", bundle.plugins.len());
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(11),
            ..NodeStyle::default()
        },
        vec![
            colored_icon_tile("layers", "#6366f126", "#818cf855", "#a5b4fc", 40),
            nodes::boxed(
                NodeStyle {
                    axis: Axis::Vertical,
                    gap: Some(2),
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                vec![
                    nodes::bold(&bundle.name, TextSize::Sm, UiTone::Default),
                    nodes::text(&bundle.id, TextSize::Xs, UiTone::Muted),
                ],
            ),
            color_pill(&count_pill, "#6366f126", "#818cf855", "#a5b4fc"),
        ],
    )
}

fn bundle_footer(bundle: &CatalogBundle, installed_count: usize) -> UiNode {
    let total = bundle.plugins.len();
    let meta = if installed_count > 0 && installed_count < total {
        format!("v{} · {installed_count}/{total} installed", bundle.version)
    } else {
        format!("v{}", bundle.version)
    };
    let mut children = vec![nodes::text(meta, TextSize::Xs, UiTone::Muted)];
    if total > 0 && installed_count == total {
        children.push(nodes::badge("Installed", UiTone::Success));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(8),
            height: Some(24),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            ..NodeStyle::default()
        },
        children,
    )
}

fn format_members(plugins: &[String]) -> String {
    if plugins.is_empty() {
        return "Includes: none".to_owned();
    }
    const MAX_SHOWN: usize = 3;
    if plugins.len() <= MAX_SHOWN {
        return format!("Includes: {}", plugins.join(", "));
    }
    let head = plugins[..MAX_SHOWN].join(", ");
    format!("Includes: {head} +{} more", plugins.len() - MAX_SHOWN)
}
