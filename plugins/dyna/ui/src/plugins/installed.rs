use std::collections::BTreeMap;

use dyna_ui_nodes::{self as nodes, Action};
use nacho_contracts::runtime::RuntimeTarget;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};

use super::model::{
    KernelStatus, PluginRow, PluginsViewState, failed_reason, is_active, is_disabled,
    pending_missing,
};
use super::{ACTION_SET_FILTER, ACTION_SET_SEARCH, group_style, row_style};

pub(super) fn section(
    status: Result<&KernelStatus, &str>,
    view: &PluginsViewState,
    runtimes: &BTreeMap<String, RuntimeTarget>,
) -> Vec<UiNode> {
    let status = match status {
        Ok(status) => status,
        Err(message) => return vec![error_card(message)],
    };
    let total = status.plugins.len();
    let active_count = status.plugins.iter().filter(|row| is_active(row)).count();
    let inactive_count = total.saturating_sub(active_count);
    let filtered: Vec<&PluginRow> = status
        .plugins
        .iter()
        .filter(|row| matches_filter(row, view))
        .collect();
    vec![
        toolbar(view, total, active_count, inactive_count),
        plugins_list(&filtered, status.plugins.is_empty(), runtimes),
    ]
}

fn error_card(message: &str) -> UiNode {
    nodes::boxed(
        group_style(),
        vec![nodes::boxed(
            row_style(16, 16),
            vec![
                icon_tile("alert-circle", UiTone::Danger),
                nodes::boxed(
                    NodeStyle {
                        axis: Axis::Vertical,
                        gap: Some(3),
                        flex_grow: Some(1),
                        ..NodeStyle::default()
                    },
                    vec![
                        nodes::bold("Unable to read installed plugins", TextSize::Sm, UiTone::Danger),
                        nodes::text(message, TextSize::Xs, UiTone::Muted),
                    ],
                ),
            ],
        )],
    )
}

fn toolbar(
    view: &PluginsViewState,
    total: usize,
    active_count: usize,
    inactive_count: usize,
) -> UiNode {
    let search = UiNode::TextInput {
        field_id: "plugins_search".to_owned(),
        placeholder: "Filter plugins by id or service...".to_owned(),
        value: view.query.clone(),
        icon: Some("search".to_owned()),
        shortcut_hint: None,
        masked: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        submit_action: Some(ACTION_SET_SEARCH.to_owned()),
    };
    let search_wrap = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![search],
    );
    let pills = nodes::row(
        6,
        vec![
            filter_button("all", &format!("All ({total})"), &view.filter),
            filter_button("active", &format!("Active ({active_count})"), &view.filter),
            filter_button("inactive", &format!("Off ({inactive_count})"), &view.filter),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![search_wrap, pills],
    )
}

fn filter_button(id: &str, label: &str, current: &str) -> UiNode {
    let selected = current == id || (id == "all" && current != "active" && current != "inactive");
    Action::new(ID, &format!("plugins-filter-{id}"), SERVICE, ACTION_SET_FILTER)
        .label(label)
        .variant(if selected {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        })
        .payload(json!({ "filter": id }))
        .build()
}

fn matches_filter(row: &PluginRow, view: &PluginsViewState) -> bool {
    let state_ok = match view.filter.as_str() {
        "active" => is_active(row),
        "inactive" => !is_active(row),
        _ => true,
    };
    if !state_ok {
        return false;
    }
    let query = view.query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    row.id.to_ascii_lowercase().contains(&query)
        || row
            .provides
            .iter()
            .any(|svc| svc.to_ascii_lowercase().contains(&query))
        || row
            .requires
            .iter()
            .any(|svc| svc.to_ascii_lowercase().contains(&query))
}

fn plugins_list(
    rows: &[&PluginRow],
    kernel_empty: bool,
    runtimes: &BTreeMap<String, RuntimeTarget>,
) -> UiNode {
    if rows.is_empty() {
        let copy = if kernel_empty {
            "No plugins are currently loaded in the kernel."
        } else {
            "No plugins match the current filter."
        };
        return nodes::boxed(
            group_style(),
            vec![nodes::boxed(
                row_style(16, 16),
                vec![nodes::text(copy, TextSize::Sm, UiTone::Muted)],
            )],
        );
    }
    let mut items = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            items.push(UiNode::Divider);
        }
        items.push(plugin_row(row, runtimes));
    }
    nodes::boxed(group_style(), items)
}

fn plugin_row(row: &PluginRow, runtimes: &BTreeMap<String, RuntimeTarget>) -> UiNode {
    let (icon_name, label_badge) = resolve_meta(row, runtimes);
    let mut title_items = vec![
        UiNode::StatusDot {
            tone: tone(row),
            size: Some(6),
        },
        nodes::bold(row.id.as_str(), TextSize::Sm, UiTone::Default),
    ];
    if let Some(label) = label_badge {
        title_items.push(nodes::badge(label, UiTone::Accent));
    }
    if !row.version.is_empty() {
        title_items.push(nodes::badge(format!("v{}", row.version), UiTone::Muted));
    }
    if let Some((badge_text, badge_tone)) = state_badge(row) {
        title_items.push(nodes::badge(badge_text, badge_tone));
    }
    let mut info_lines = vec![
        nodes::row(6, title_items),
        nodes::text(services_summary(row), TextSize::Xs, UiTone::Muted),
    ];
    if let Some((detail, detail_tone)) = state_detail(row) {
        info_lines.push(nodes::text(detail, TextSize::Xs, detail_tone));
    }
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(3),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        info_lines,
    );
    nodes::boxed(row_style(16, 12), vec![icon_tile(&icon_name, UiTone::Muted), info])
}

fn resolve_meta(
    row: &PluginRow,
    runtimes: &BTreeMap<String, RuntimeTarget>,
) -> (String, Option<String>) {
    if let Some(runtime) = runtimes.get(&row.id) {
        let icon = if runtime.icon.trim().is_empty() {
            "laptop".to_owned()
        } else {
            runtime.icon.clone()
        };
        return (icon, Some(runtime.label.clone()));
    }
    (fallback_icon(row).to_owned(), None)
}

fn fallback_icon(row: &PluginRow) -> &'static str {
    let id = row.id.as_str();
    if id.contains("provider") || id.contains("model") || id.contains("account") || id == "nacho.llm" {
        "zap"
    } else if id.contains("runtime") || id.contains("sandbox") {
        "laptop"
    } else if id.contains(".ui") || id.ends_with("-ui") || id == "dyna.home" {
        "panel-left"
    } else if id.contains("github") || id.contains("rooms") {
        "git-branch"
    } else if id.contains("tools") || id.contains("codemode") || id.contains("jobs") {
        "file-code"
    } else if id.contains("projects") || id.contains("file") || id.contains("preview") {
        "folder"
    } else if id.contains("host.") || id.contains("connect") || id.contains("rpc") {
        "sliders-horizontal"
    } else if id.contains("loop") || id.contains("acp") {
        "bot"
    } else {
        "puzzle"
    }
}

fn state_badge(row: &PluginRow) -> Option<(&'static str, UiTone)> {
    if is_active(row) {
        None
    } else if is_disabled(row) {
        Some(("Off", UiTone::Muted))
    } else if failed_reason(row).is_some() {
        Some(("Failed", UiTone::Danger))
    } else {
        Some(("Pending", UiTone::Warning))
    }
}

fn state_detail(row: &PluginRow) -> Option<(String, UiTone)> {
    if let Some(reason) = failed_reason(row) {
        return Some((format!("Error: {reason}"), UiTone::Danger));
    }
    if let Some(missing) = pending_missing(row)
        && !missing.is_empty()
    {
        return Some((format!("Waiting for: {}", missing.join(", ")), UiTone::Warning));
    }
    None
}

fn services_summary(row: &PluginRow) -> String {
    let provides = if row.provides.is_empty() {
        "Provides: none".to_owned()
    } else {
        format!("Provides: {}", row.provides.join(", "))
    };
    if row.requires.is_empty() {
        provides
    } else {
        format!("{provides} · Requires: {}", row.requires.join(", "))
    }
}

fn icon_tile(name: &str, icon_tone: UiTone) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            width: Some(32),
            height: Some(32),
            radius: Some(8),
            bg: Some(SurfaceBg::Hover),
            border: Some(BorderSide::All),
            align: Some(Align::Center),
            justify: Some(Justify::Center),
            ..NodeStyle::default()
        },
        vec![nodes::icon(name, 14, icon_tone)],
    )
}

fn tone(row: &PluginRow) -> UiTone {
    if failed_reason(row).is_some() {
        UiTone::Danger
    } else if is_active(row) {
        UiTone::Success
    } else if is_disabled(row) {
        UiTone::Muted
    } else {
        UiTone::Warning
    }
}
