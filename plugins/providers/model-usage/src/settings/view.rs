use dyna_ui_nodes::{
    self as nodes, Action, Dropdown, MenuItem, group, group_heading, icon_tile, section_title,
};
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, TextSize, UiNode, UiTone,
};
use serde_json::json;

use crate::manifest::{ID, SERVICE};
use crate::model::{
    PollingPreset, UsageProviderKind, UsageSettings, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailableReason, is_account_source,
};

use super::{
    ACTION_ADD_OPEN, ACTION_REFRESH, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP,
    ACTION_SET_PRESET, ACTION_TOGGLE, UiState, form,
};

const STANDALONE_KINDS: [(UsageProviderKind, &str); 8] = [
    (
        UsageProviderKind::MistralVibe,
        "Mistral API key billing budget",
    ),
    (UsageProviderKind::Grok, "Grok credit usage periods"),
    (UsageProviderKind::Cursor, "Cursor billing cycle usage"),
    (
        UsageProviderKind::CliProxy,
        "CLIProxyAPI hub for multiple accounts",
    ),
    (
        UsageProviderKind::Http,
        "Custom HTTP JSON quota endpoint",
    ),
    (UsageProviderKind::Codex, "Standalone ChatGPT Codex token"),
    (UsageProviderKind::Claude, "Standalone Claude OAuth token"),
    (
        UsageProviderKind::OpenCodeGo,
        "Standalone OpenCode Go API key",
    ),
];

pub(super) fn usage_section(
    sources: &[UsageSourceConfig],
    snapshots: &[UsageSourceSnapshot],
    settings: &UsageSettings,
    state: &UiState,
) -> UiNode {
    let mut children = vec![
        section_title(
            "Usage",
            "Track subscription windows and billing budgets across connected accounts and standalone sources.",
        ),
        polling_group(settings),
    ];
    let (synced, manual): (Vec<&UsageSourceConfig>, Vec<&UsageSourceConfig>) =
        sources.iter().partition(|s| is_account_source(&s.id));
    if !synced.is_empty() {
        let heading = format!("CONNECTED ACCOUNTS · {}", synced.len());
        let rows = synced
            .into_iter()
            .map(|src| source_row(src, find_snapshot(snapshots, &src.id), state, true))
            .collect();
        children.push(group(group_heading(&heading), rows));
    }
    let manual_heading = if manual.is_empty() {
        "STANDALONE SOURCES".to_owned()
    } else {
        format!("STANDALONE SOURCES · {}", manual.len())
    };
    let manual_rows = if manual.is_empty() {
        vec![empty_manual_row()]
    } else {
        manual
            .into_iter()
            .map(|src| source_row(src, find_snapshot(snapshots, &src.id), state, false))
            .collect()
    };
    children.push(group(group_heading(&manual_heading), manual_rows));
    children.push(add_source_group(state));
    if state.adding_kind.is_none() {
        if let Some(error) = &state.error {
            children.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Danger));
        } else if let Some(notice) = &state.notice {
            children.push(nodes::text(notice.as_str(), TextSize::Xs, UiTone::Muted));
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

fn polling_group(settings: &UsageSettings) -> UiNode {
    let cadence_info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Polling cadence", TextSize::Sm, UiTone::Default),
            nodes::text(cadence_subtitle(settings), TextSize::Xs, UiTone::Muted),
        ],
    );
    let cadence_row = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(12, vec![icon_tile("clock", false), cadence_info]),
            preset_dropdown(settings.preset),
        ],
    );
    let refresh_info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("Check usage now", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Poll all enabled sources immediately",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let refresh = Action::new(ID, "usage-settings-refresh", SERVICE, ACTION_REFRESH)
        .icon("refresh-cw")
        .label("Refresh now")
        .variant(ButtonVariant::Secondary)
        .payload(json!({}))
        .build();
    let refresh_row = nodes::boxed(
        row_style(),
        vec![
            nodes::row(12, vec![icon_tile("refresh-cw", false), refresh_info]),
            refresh,
        ],
    );
    group(group_heading("POLLING"), vec![cadence_row, refresh_row])
}

fn preset_dropdown(current: PollingPreset) -> UiNode {
    let presets = [
        (PollingPreset::Performance, "Fast", "Every 1 minute"),
        (PollingPreset::Balanced, "Balanced", "Every 5 minutes"),
        (PollingPreset::BatterySaver, "Relaxed", "Every 15 minutes"),
        (PollingPreset::Manual, "Manual", "Refresh on demand only"),
    ];
    let items = presets
        .into_iter()
        .map(|(preset, label, sub)| {
            let mut item = MenuItem::new(
                format!("preset-{preset:?}").to_ascii_lowercase(),
                label,
                ID,
                SERVICE,
                ACTION_SET_PRESET,
            )
            .subtitle(sub)
            .payload(json!({ "preset": preset }))
            .build();
            item.active = preset == current;
            item
        })
        .collect();
    Dropdown::new("model-usage-preset", preset_label(current))
        .items(items)
        .build()
}

fn preset_label(preset: PollingPreset) -> &'static str {
    match preset {
        PollingPreset::Performance => "Fast",
        PollingPreset::Balanced => "Balanced",
        PollingPreset::BatterySaver => "Relaxed",
        PollingPreset::Manual => "Manual",
        PollingPreset::Custom => "Custom",
    }
}

fn cadence_subtitle(settings: &UsageSettings) -> String {
    match settings.preset {
        PollingPreset::Performance => "Checks usage every 1 minute".to_owned(),
        PollingPreset::Balanced => "Checks usage every 5 minutes".to_owned(),
        PollingPreset::BatterySaver => "Checks usage every 15 minutes".to_owned(),
        PollingPreset::Manual => "Automatic polling paused; refresh on demand".to_owned(),
        PollingPreset::Custom if settings.poll_interval_secs == 0 => {
            "Automatic polling paused; refresh on demand".to_owned()
        }
        PollingPreset::Custom => format!("Custom interval ({}s)", settings.poll_interval_secs),
    }
}

fn source_row(
    source: &UsageSourceConfig,
    snapshot: Option<&UsageSourceSnapshot>,
    state: &UiState,
    auto_synced: bool,
) -> UiNode {
    let (status_label, status_tone) = source_status_badge(source, snapshot);
    let mut title_items = vec![
        nodes::bold(source.label.as_str(), TextSize::Sm, UiTone::Default),
        nodes::badge(status_label, status_tone),
    ];
    if auto_synced {
        title_items.push(nodes::badge("Auto-synced", UiTone::Muted));
    }
    let mut lines = vec![
        nodes::row(8, title_items),
        nodes::text(source_subtitle(source, snapshot), TextSize::Xs, UiTone::Muted),
    ];
    if let Some(err) = source_error_text(source, snapshot) {
        lines.push(nodes::text(err, TextSize::Xs, UiTone::Warning));
    }
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        lines,
    );
    let right = source_controls(source, state, auto_synced);
    nodes::boxed(
        row_style(),
        vec![
            nodes::row(12, vec![icon_tile(source.kind.icon(), !source.enabled), info]),
            right,
        ],
    )
}

fn source_controls(source: &UsageSourceConfig, state: &UiState, auto_synced: bool) -> UiNode {
    if !auto_synced && state.removing_id.as_deref() == Some(source.id.as_str()) {
        return nodes::row(
            8,
            vec![
                Action::new(ID, &format!("usage-keep-{}", source.id), SERVICE, ACTION_REMOVE_KEEP)
                    .label("Keep")
                    .variant(ButtonVariant::Ghost)
                    .payload(json!({}))
                    .build(),
                Action::new(ID, &format!("usage-rm-{}", source.id), SERVICE, ACTION_REMOVE)
                    .icon("trash")
                    .label("Remove")
                    .variant(ButtonVariant::Danger)
                    .payload(json!({}))
                    .build(),
            ],
        );
    }
    let toggle = Action::new(
        ID,
        &format!("usage-toggle-{}", source.id),
        SERVICE,
        ACTION_TOGGLE,
    )
    .label(if source.enabled { "Disable" } else { "Enable" })
    .variant(if source.enabled {
        ButtonVariant::Ghost
    } else {
        ButtonVariant::Secondary
    })
    .payload(json!({ "id": source.id }))
    .build();
    let mut items = vec![toggle];
    if !auto_synced {
        items.push(
            Action::new(
                ID,
                &format!("usage-rm-ask-{}", source.id),
                SERVICE,
                ACTION_REMOVE_ASK,
            )
            .icon("trash")
            .tooltip("Remove source")
            .variant(ButtonVariant::CompactIcon)
            .payload(json!({ "id": source.id }))
            .build(),
        );
    }
    nodes::row(8, items)
}

fn add_source_group(state: &UiState) -> UiNode {
    let rows = STANDALONE_KINDS
        .into_iter()
        .map(|(kind, subtitle)| add_kind_row(kind, subtitle, state))
        .collect();
    group(group_heading("ADD SOURCE"), rows)
}

fn add_kind_row(kind: UsageProviderKind, subtitle: &str, state: &UiState) -> UiNode {
    let expanded = state.adding_kind == Some(kind);
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold(kind.display_name(), TextSize::Sm, UiTone::Default),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let hint = if expanded { "Cancel" } else { "Add" };
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let right = nodes::row(
        8,
        vec![
            nodes::text(hint, TextSize::Xs, UiTone::Muted),
            nodes::icon(chevron, 14, UiTone::Muted),
        ],
    );
    let header = UiNode::Clickable {
        id: format!("usage-add-kind-{kind:?}").to_ascii_lowercase(),
        style: row_style(),
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_ADD_OPEN.to_owned(),
        payload: json!({ "kind": kind }),
        children: vec![nodes::row(12, vec![icon_tile(kind.icon(), true), info]), right],
        context_menu: Vec::new(),
    };
    if !expanded {
        return header;
    }
    nodes::column(
        0,
        vec![header, form::add_panel(kind, state.generation, state.error.as_deref())],
    )
}

fn empty_manual_row() -> UiNode {
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("No standalone sources added", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Add Grok, Cursor, CLIProxyAPI, Mistral Vibe, HTTP quota, or manual provider keys below.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![icon_tile("activity", true), info],
    )
}

fn find_snapshot<'a>(
    snapshots: &'a [UsageSourceSnapshot],
    source_id: &str,
) -> Option<&'a UsageSourceSnapshot> {
    snapshots.iter().find(|s| s.source_id == source_id)
}

fn source_status_badge(
    source: &UsageSourceConfig,
    snapshot: Option<&UsageSourceSnapshot>,
) -> (&'static str, UiTone) {
    if !source.enabled {
        return ("Paused", UiTone::Muted);
    }
    let Some(snap) = snapshot else {
        return ("Pending", UiTone::Muted);
    };
    if snap.error.is_some() && snap.accounts.is_empty() {
        return ("Error", UiTone::Danger);
    }
    if let Some(unavail) = snap.accounts.iter().find_map(|a| a.unavailable.as_ref()) {
        return match unavail.reason {
            UsageUnavailableReason::Unsupported => ("Unsupported", UiTone::Muted),
            UsageUnavailableReason::ProbeFailed => ("Unavailable", UiTone::Warning),
        };
    }
    if snap.error.is_some() {
        return ("Stale", UiTone::Warning);
    }
    ("Active", UiTone::Success)
}

fn source_subtitle(source: &UsageSourceConfig, snapshot: Option<&UsageSourceSnapshot>) -> String {
    let name = source.kind.display_name();
    if let Some(ep) = source.endpoint.as_deref().filter(|s| !s.trim().is_empty()) {
        return format!("{name} · {ep}");
    }
    if let Some(snap) = snapshot {
        let window_count: usize = snap.accounts.iter().map(|a| a.windows.len()).sum();
        if window_count > 0 {
            let suffix = if window_count == 1 { "window" } else { "windows" };
            return format!("{name} · {window_count} {suffix}");
        }
    }
    name.to_owned()
}

fn source_error_text(
    source: &UsageSourceConfig,
    snapshot: Option<&UsageSourceSnapshot>,
) -> Option<String> {
    if !source.enabled {
        return None;
    }
    let snap = snapshot?;
    if let Some(err) = &snap.error {
        return Some(err.clone());
    }
    snap.accounts
        .iter()
        .find_map(|a| a.unavailable.as_ref().and_then(|u| u.message.clone()))
}

fn row_style() -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    }
}
