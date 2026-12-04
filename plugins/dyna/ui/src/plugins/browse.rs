use std::collections::BTreeMap;

use dyna_ui_nodes::{self as nodes, Action};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, FontWeightSpec, Justify, NodeStyle, SurfaceBg,
    TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};

use super::bundles;
use super::model::{Catalog, CatalogBundle, CatalogPlugin, CatalogState, PluginsViewState};
use super::{ACTION_REFRESH, ACTION_SET_CATEGORY, ACTION_SET_SEARCH, group_style, row_style};

pub(super) fn section(
    view: &PluginsViewState,
    catalog_state: &CatalogState,
    installed: &BTreeMap<String, String>,
) -> Vec<UiNode> {
    let mut sections = vec![storefront_banner(catalog_state)];
    match catalog_state {
        CatalogState::NotLoaded => {
            sections.push(not_loaded_card());
        }
        CatalogState::Error { message, cached } => {
            if let Some(catalog) = cached {
                sections.push(error_banner(message));
                sections.extend(catalog_sections(view, catalog, installed));
            } else {
                sections.push(error_card(message));
            }
        }
        CatalogState::Loaded { catalog } => {
            sections.extend(catalog_sections(view, catalog, installed));
        }
    }
    sections
}

fn catalog_sections(
    view: &PluginsViewState,
    catalog: &Catalog,
    installed: &BTreeMap<String, String>,
) -> Vec<UiNode> {
    let mut sections = vec![browse_toolbar(view, catalog)];
    if catalog.plugins.is_empty() && catalog.bundles.is_empty() {
        sections.push(empty_catalog_card());
        return sections;
    }
    let matched_bundles: Vec<&CatalogBundle> = catalog
        .bundles
        .iter()
        .filter(|bundle| bundles::matches_bundle(bundle, view))
        .collect();
    if view.category.trim() == "bundles" {
        if matched_bundles.is_empty() {
            sections.push(empty_box("No bundles match the current search."));
        } else {
            sections.push(bundles::section(&matched_bundles, installed));
        }
        return sections;
    }
    if !matched_bundles.is_empty() {
        sections.push(bundles::section(&matched_bundles, installed));
    }
    let items: Vec<&CatalogPlugin> = catalog
        .plugins
        .iter()
        .filter(|item| matches_browse(item, view))
        .collect();
    if items.is_empty() && matched_bundles.is_empty() {
        sections.push(empty_box("No plugins match the current search or category."));
    } else if !items.is_empty() {
        if matched_bundles.is_empty() {
            sections.push(catalog_list(&items, installed));
        } else {
            sections.push(plugins_section(&items, installed));
        }
    }
    sections
}

fn plugins_section(items: &[&CatalogPlugin], installed: &BTreeMap<String, String>) -> UiNode {
    let header = nodes::row(
        8,
        vec![
            nodes::bold("Plugins", TextSize::Sm, UiTone::Default),
            nodes::badge(format!("{}", items.len()), UiTone::Muted),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![header, catalog_list(items, installed)],
    )
}

fn browse_toolbar(view: &PluginsViewState, catalog: &Catalog) -> UiNode {
    let search = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: "plugins_search".to_owned(),
            placeholder: "Search official catalog...".to_owned(),
            value: view.query.clone(),
            icon: Some("search".to_owned()),
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some(ACTION_SET_SEARCH.to_owned()),
        }],
    );
    let mut categories = vec!["all"];
    if !catalog.bundles.is_empty() {
        categories.push("bundles");
    }
    categories.extend(["providers", "ui", "runtimes", "tools", "core", "themes"]);
    let pills: Vec<UiNode> = categories
        .iter()
        .map(|cat| category_button(cat, &view.category))
        .collect();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![search, nodes::row(6, pills)],
    )
}

fn category_button(cat: &str, current: &str) -> UiNode {
    let active = current == cat || (cat == "all" && current.is_empty());
    let label = match cat {
        "bundles" => "Bundles",
        "providers" => "Providers",
        "runtimes" => "Runtimes",
        "ui" => "UI",
        "tools" => "Tools",
        "core" => "Core",
        "themes" => "Themes",
        _ => "All",
    };
    Action::new(ID, &format!("plugins-cat-{cat}"), SERVICE, ACTION_SET_CATEGORY)
        .label(label)
        .variant(if active {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        })
        .payload(json!({ "category": cat }))
        .build()
}

fn matches_browse(item: &CatalogPlugin, view: &PluginsViewState) -> bool {
    let cat = view.category.trim();
    if !cat.is_empty() && cat != "all" && item.category != cat {
        return false;
    }
    let query = view.query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    item.id.to_ascii_lowercase().contains(&query)
        || item.name.to_ascii_lowercase().contains(&query)
        || item.summary.to_ascii_lowercase().contains(&query)
}

fn not_loaded_card() -> UiNode {
    let refresh = Action::new(ID, "marketplace-refresh-empty", SERVICE, ACTION_REFRESH)
        .icon("refresh-cw")
        .label("Refresh catalog")
        .variant(ButtonVariant::Primary)
        .build();
    state_action_card(
        "Official catalog not loaded yet",
        "Refresh to fetch the signed official Nacho catalog and verify its Ed25519 signature. Nothing is fetched automatically.",
        UiTone::Default,
        Some(refresh),
    )
}

fn empty_catalog_card() -> UiNode {
    state_action_card(
        "No plugins in the official catalog",
        "The signed official catalog returned no plugins or bundles.",
        UiTone::Default,
        None,
    )
}

fn error_card(message: &str) -> UiNode {
    let retry = Action::new(ID, "marketplace-retry", SERVICE, ACTION_REFRESH)
        .icon("refresh-cw")
        .label("Retry refresh")
        .variant(ButtonVariant::Primary)
        .build();
    state_action_card(
        "Failed to load official catalog",
        message,
        UiTone::Danger,
        Some(retry),
    )
}

fn error_banner(message: &str) -> UiNode {
    state_action_card(
        "Refresh failed (showing last verified catalog)",
        message,
        UiTone::Danger,
        None,
    )
}

fn state_action_card(
    title: &str,
    body: &str,
    title_tone: UiTone,
    action: Option<UiNode>,
) -> UiNode {
    let mut children = vec![nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(3),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(title, TextSize::Sm, title_tone),
            nodes::text(body, TextSize::Xs, UiTone::Muted),
        ],
    )];
    if let Some(btn) = action {
        children.push(btn);
    }
    nodes::boxed(
        group_style(),
        vec![nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                align: Some(Align::Center),
                justify: Some(Justify::Between),
                padding_x: Some(16),
                padding_y: Some(16),
                gap: Some(12),
                ..NodeStyle::default()
            },
            children,
        )],
    )
}

fn banner_subtitle(state: &CatalogState) -> String {
    match state {
        CatalogState::NotLoaded => {
            "Official Nacho signed catalog · Fetched only on request · Read-only".to_owned()
        }
        CatalogState::Error { cached: None, .. } => {
            "Official Nacho signed catalog · Last refresh failed".to_owned()
        }
        CatalogState::Loaded { catalog }
        | CatalogState::Error {
            cached: Some(catalog),
            ..
        } => {
            if catalog.bundles.is_empty() {
                format!(
                    "{} signed WASM plugins · Official Nacho catalog · Ed25519 verified",
                    catalog.plugins.len()
                )
            } else {
                format!(
                    "{} signed WASM plugins · {} bundles · Official Nacho catalog · Ed25519 verified",
                    catalog.plugins.len(),
                    catalog.bundles.len()
                )
            }
        }
    }
}

fn storefront_banner(state: &CatalogState) -> UiNode {
    let subtitle = banner_subtitle(state);
    let badge = nodes::badge("Official catalog", UiTone::Accent);
    let title = UiNode::RichText {
        value: "Discover Plugins".to_owned(),
        size: TextSize::Lg,
        tone: UiTone::Default,
        bold: true,
        mono: false,
        color: None,
        size_px: Some(18),
        weight: Some(FontWeightSpec::Bold),
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(14),
            padding_x: Some(16),
            padding_y: Some(14),
            radius: Some(12),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![
            nodes::boxed(
                NodeStyle {
                    axis: Axis::Vertical,
                    gap: Some(5),
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                vec![
                    nodes::row(8, vec![title, badge]),
                    nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
                ],
            ),
            nodes::icon_tile("sparkles", false),
        ],
    )
}

fn category_meta(category: &str) -> (&'static str, &'static str) {
    match category.trim().to_ascii_lowercase().as_str() {
        "providers" => ("cpu", "Providers"),
        "ui" => ("layout-grid", "UI"),
        "runtimes" => ("cloud", "Runtimes"),
        "tools" => ("wrench", "Tools"),
        "core" => ("layers", "Core"),
        "themes" => ("palette", "Themes"),
        _ => ("package", "Plugin"),
    }
}

fn catalog_list(items: &[&CatalogPlugin], installed: &BTreeMap<String, String>) -> UiNode {
    nodes::column(
        12,
        items
            .iter()
            .map(|item| catalog_card(item, installed.get(&item.id).map(String::as_str)))
            .collect(),
    )
}

fn catalog_card_head(item: &CatalogPlugin, icon: &str, label: &str) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(11),
            ..NodeStyle::default()
        },
        vec![
            nodes::icon_tile(icon, true),
            nodes::boxed(
                NodeStyle {
                    axis: Axis::Vertical,
                    gap: Some(2),
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                vec![
                    nodes::bold(&item.name, TextSize::Sm, UiTone::Default),
                    nodes::text(&item.id, TextSize::Xs, UiTone::Muted),
                ],
            ),
            nodes::badge(label, UiTone::Muted),
        ],
    )
}

fn catalog_card(item: &CatalogPlugin, installed_version: Option<&str>) -> UiNode {
    let (icon, label) = category_meta(&item.category);
    let summary = if item.summary.trim().is_empty() {
        item.id.clone()
    } else {
        item.summary.clone()
    };
    let mut foot_items = vec![nodes::text(
        format!("v{}", item.version),
        TextSize::Xs,
        UiTone::Muted,
    )];
    if let Some(installed_badge) = installed_status_badge(item, installed_version) {
        foot_items.push(installed_badge);
    }
    let foot = nodes::justify_row(8, Justify::Between, foot_items);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            padding_x: Some(15),
            padding_y: Some(14),
            radius: Some(12),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        vec![
            catalog_card_head(item, icon, label),
            nodes::text(summary, TextSize::Xs, UiTone::Muted),
            foot,
        ],
    )
}

fn installed_status_badge(item: &CatalogPlugin, installed_version: Option<&str>) -> Option<UiNode> {
    let ver = installed_version?;
    if ver.is_empty() || ver == item.version {
        Some(nodes::badge("Installed", UiTone::Success))
    } else {
        Some(nodes::badge(format!("Installed v{ver}"), UiTone::Accent))
    }
}

fn empty_box(text: &str) -> UiNode {
    nodes::boxed(
        group_style(),
        vec![nodes::boxed(
            row_style(16, 16),
            vec![nodes::text(text, TextSize::Sm, UiTone::Muted)],
        )],
    )
}
