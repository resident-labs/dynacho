use dyna_ui_nodes::{self as nodes, Action, group, group_heading, icon_tile};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, OverflowMode, SurfaceBg, TextSize,
    UiActionRes, UiNode, UiSurface, UiTone,
};
use serde_json::{Value, json};

use crate::host::Host;
use crate::manifest::{ID, SERVICE, UI_SHELL};
use crate::model::{
    UsageAccountSnapshot, UsageSourceSnapshot, UsageUnavailableReason, UsageWindow,
};

pub(crate) const SLOT_HOME: &str = "home_cards";
pub(crate) const PROVIDER_ID: &str = "dyna.model-usage.home-card";
pub(crate) const ACTION_REFRESH: &str = "model_usage.refresh";
pub(crate) const PRIORITY: i32 = 20;

pub(crate) async fn register<H: Host>(host: &H) {
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT_HOME,
        "priority": PRIORITY,
    });
    let _ = host
        .call(UI_SHELL, "register_slot_provider", provider)
        .await;
}

pub(crate) async fn unregister<H: Host>(host: &H) {
    let _ = host
        .call(UI_SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub(crate) fn render_surface(
    snapshots: &[UsageSourceSnapshot],
    source_count: usize,
    now_secs: i64,
) -> UiSurface {
    let label = group_heading("MODEL USAGE");
    let rows = collect_rows(snapshots, now_secs);
    let root = if source_count == 0 && rows.is_empty() {
        group(label, vec![empty_node()])
    } else {
        let heading = heading_with_refresh(label);
        let body = if rows.is_empty() {
            vec![pending_node()]
        } else {
            rows
        };
        group(heading, body)
    };
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root,
    }
}

pub(crate) fn action_ok(ok: bool, message: Option<String>) -> UiActionRes {
    UiActionRes {
        ok,
        message,
        data: Value::Null,
    }
}

fn heading_with_refresh(label: UiNode) -> UiNode {
    let refresh = Action::new(ID, "dyna.model-usage.refresh", SERVICE, ACTION_REFRESH)
        .icon("refresh-cw")
        .tooltip("Refresh usage")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({}))
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            height: Some(16),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            overflow: Some(OverflowMode::Visible),
            ..NodeStyle::default()
        },
        vec![label, refresh],
    )
}

fn collect_rows(snapshots: &[UsageSourceSnapshot], now_secs: i64) -> Vec<UiNode> {
    let mut rows = Vec::new();
    for source in snapshots {
        if source.accounts.is_empty() {
            if let Some(err) = source.error.as_deref() {
                rows.push(source_error_row(source, err));
            }
            continue;
        }
        for account in &source.accounts {
            rows.push(account_row(source, account, now_secs));
        }
    }
    rows
}

fn source_error_row(source: &UsageSourceSnapshot, error: &str) -> UiNode {
    let title = nodes::row(
        8,
        vec![
            nodes::bold(source.label.as_str(), TextSize::Sm, UiTone::Default),
            nodes::badge("Unavailable", UiTone::Warning),
        ],
    );
    let info = vertical(
        2,
        vec![
            title,
            nodes::text(source.kind.display_name(), TextSize::Xs, UiTone::Muted),
            nodes::text(error, TextSize::Xs, UiTone::Warning),
        ],
    );
    nodes::boxed(
        row_style(Align::Start),
        vec![icon_tile(source.kind.icon(), false), info],
    )
}

fn account_row(
    source: &UsageSourceSnapshot,
    account: &UsageAccountSnapshot,
    now_secs: i64,
) -> UiNode {
    let (badge_label, badge_tone) = account_badge(account, source.error.is_some());
    let title = nodes::row(
        8,
        vec![
            nodes::bold(account.label.as_str(), TextSize::Sm, UiTone::Default),
            nodes::badge(badge_label, badge_tone),
        ],
    );
    let subtitle = account_subtitle(source, account);
    let header = vertical(
        2,
        vec![
            title,
            nodes::text(subtitle.as_str(), TextSize::Xs, UiTone::Muted),
        ],
    );
    let mut details: Vec<UiNode> = account
        .windows
        .iter()
        .map(|w| window_node(w, now_secs))
        .collect();
    if let Some(warning) = account_warning(source, account) {
        details.push(nodes::text(warning.as_str(), TextSize::Xs, UiTone::Warning));
    }
    let (info, align) = if details.is_empty() {
        (header, Align::Center)
    } else {
        (
            vertical(12, vec![header, vertical(8, details)]),
            Align::Start,
        )
    };
    nodes::boxed(
        row_style(align),
        vec![icon_tile(account.provider.icon(), false), info],
    )
}

fn account_badge(account: &UsageAccountSnapshot, source_has_error: bool) -> (&'static str, UiTone) {
    if account.windows.iter().any(is_spent) {
        return ("Spent", UiTone::Warning);
    }
    if let Some(unavail) = &account.unavailable {
        return match unavail.reason {
            UsageUnavailableReason::Unsupported => ("Unsupported", UiTone::Muted),
            UsageUnavailableReason::ProbeFailed if !account.windows.is_empty() => {
                ("Stale", UiTone::Warning)
            }
            UsageUnavailableReason::ProbeFailed => ("Unavailable", UiTone::Warning),
        };
    }
    if source_has_error && !account.windows.is_empty() {
        return ("Stale", UiTone::Warning);
    }
    ("Active", UiTone::Success)
}

fn account_subtitle(source: &UsageSourceSnapshot, account: &UsageAccountSnapshot) -> String {
    let provider_name = account.provider.display_name();
    let plan = account
        .plan
        .as_deref()
        .filter(|p| !p.eq_ignore_ascii_case(provider_name));
    match (plan, account.email.as_deref()) {
        (Some(plan), Some(email)) => format!("{provider_name} · {plan} · {email}"),
        (Some(plan), None) => format!("{provider_name} · {plan}"),
        (None, Some(email)) => format!("{provider_name} · {email}"),
        (None, None) if source.label != account.label => {
            format!("{provider_name} · {}", source.label)
        }
        (None, None) if account.windows.is_empty() && account.unavailable.is_none() => {
            format!("{provider_name} · No usage windows reported")
        }
        (None, None) => provider_name.to_owned(),
    }
}

fn account_warning(source: &UsageSourceSnapshot, account: &UsageAccountSnapshot) -> Option<String> {
    if let Some(unavail) = &account.unavailable {
        return unavail.message.clone();
    }
    if source.error.is_some() {
        return source.error.clone();
    }
    if account.zero_spend_cap {
        return Some("Extra spend cap is $0/month.".to_owned());
    }
    None
}

fn window_node(window: &UsageWindow, now_secs: i64) -> UiNode {
    let used = window.used_percent.clamp(0.0, 100.0);
    let resets = reset_in(window.resets_at, now_secs);
    if is_spent(window) {
        return spent_window(format!("{} · limit reached{resets}", window.label));
    }
    UiNode::Progress {
        value: used.round() as u32,
        max: 100,
        label: Some(format!("{}{resets}", window.label)),
    }
}

fn spent_window(label: String) -> UiNode {
    let total = UiNode::RichText {
        value: "100/100".to_owned(),
        size: TextSize::Xs,
        tone: UiTone::Warning,
        bold: false,
        mono: true,
        color: None,
        size_px: None,
        weight: None,
    };
    let bar = nodes::boxed(
        NodeStyle {
            height: Some(6),
            radius: Some(99),
            bg: Some(SurfaceBg::WarningSoft),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    let count = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            width: Some(56),
            justify: Some(Justify::End),
            ..NodeStyle::default()
        },
        vec![total],
    );
    let header = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Start),
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![
            nodes::grow(nodes::text(label, TextSize::Xs, UiTone::Warning)),
            count,
        ],
    );
    nodes::column(4, vec![header, bar])
}

fn empty_node() -> UiNode {
    let info = vertical(
        2,
        vec![
            nodes::bold("No usage sources configured", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Connect accounts in Settings > Accounts to track Codex, Claude, OpenCode Go, and Mistral Vibe automatically, or add standalone sources in Settings > Usage.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        row_style(Align::Center),
        vec![icon_tile("sparkles", true), info],
    )
}

fn pending_node() -> UiNode {
    let info = vertical(
        2,
        vec![
            nodes::bold("Waiting for first usage check", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Configured sources poll on schedule, or use Refresh to check now.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        row_style(Align::Center),
        vec![icon_tile("sparkles", true), info],
    )
}

fn is_spent(window: &UsageWindow) -> bool {
    window.used_percent >= 100.0
}

fn reset_in(reset_at: Option<i64>, now_secs: i64) -> String {
    let Some(reset_at) = reset_at else {
        return String::new();
    };
    let secs = reset_at.saturating_sub(now_secs).max(0);
    let (days, hours, minutes) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    let span = match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    };
    format!(" · resets in {span}")
}

fn row_style(align: Align) -> NodeStyle {
    NodeStyle {
        axis: Axis::Horizontal,
        align: Some(align),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    }
}

fn vertical(gap: u16, children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(gap),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        children,
    )
}
