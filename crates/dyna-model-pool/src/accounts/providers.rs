use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::json;

use super::nodes::{self, Action};
use super::{AccountsView, section_title, settings_group_style};
use crate::api_keys;
use crate::home_card::{state_label, state_tone};
use crate::signin::{
    ACTION_CANCEL, ACTION_FINISH, ACTION_START, PendingSignIn, callback_field, vendor_name,
};
use crate::store::{AccountState, AccountSummary, Vendor};
use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};

const VENDORS: [Vendor; 2] = [Vendor::Claude, Vendor::Codex];

pub(crate) struct Row {
    pub id: String,
    pub icon: String,
    pub title: String,
    pub badge: Option<(String, UiTone)>,
    pub subtitle: String,
    pub connected: bool,
    pub expanded: bool,
    pub action: Option<(&'static str, serde_json::Value)>,
    pub hint: Option<&'static str>,
    pub dot: Option<UiTone>,
    pub panel: Option<UiNode>,
}

pub(super) fn accounts_section(view: &AccountsView) -> UiNode {
    let mut children = vec![section_title(
        "Accounts",
        "Sign in to Claude and ChatGPT, or add API keys for other providers.",
    )];
    if !view.accounts.is_empty() {
        let rows: Vec<Row> = view.accounts.iter().map(|a| account_row(view, a)).collect();
        children.push(provider_group(&format!("CONNECTED · {}", rows.len()), rows));
    }
    let rows: Vec<Row> = VENDORS.iter().map(|v| connect_row(view, *v)).collect();
    children.push(provider_group("AVAILABLE", rows));
    if view.signin.pending.is_none()
        && let Some(error) = &view.signin.error
    {
        children.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Danger));
    }
    children.push(api_keys::entry_group(view.api));
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(18),
            ..NodeStyle::default()
        },
        children,
    )
}

pub(crate) fn vendor_icon(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "sparkles",
        Vendor::Codex => "message-circle",
    }
}

fn account_row(view: &AccountsView, account: &AccountSummary) -> Row {
    let reconnectable = matches!(
        account.state,
        AccountState::SignInExpired | AccountState::Quarantined
    );
    let pending = view
        .signin
        .pending
        .as_ref()
        .filter(|pending| pending.reconnect_account_id.as_deref() == Some(account.id.as_str()));
    let action = reconnectable.then(|| match pending {
        Some(_) => (ACTION_CANCEL, json!({})),
        None => (
            ACTION_START,
            json!({ "vendor": account.vendor.as_str(), "reconnect_account_id": &account.id }),
        ),
    });
    let subtitle = match account.state {
        AccountState::SignInExpired => "Sign-in expired".to_owned(),
        AccountState::Quarantined => format!(
            "Paused after {} refused it. Reconnect to resume.",
            vendor_name(account.vendor)
        ),
        _ => format!("{} · {}", vendor_name(account.vendor), account.identity),
    };
    Row {
        id: format!("account-{}", account.id),
        icon: vendor_icon(account.vendor).to_owned(),
        title: account.label.clone(),
        badge: Some((
            state_label(account.state).to_owned(),
            state_tone(account.state),
        )),
        subtitle,
        connected: true,
        expanded: pending.is_some(),
        action,
        hint: reconnectable.then_some("Reconnect"),
        dot: Some(state_tone(account.state)),
        panel: pending.map(|p| connect_panel(p, view.signin.error.as_deref())),
    }
}

fn connect_row(view: &AccountsView, vendor: Vendor) -> Row {
    let pending = view
        .signin
        .pending
        .as_ref()
        .filter(|pending| pending.vendor == vendor && pending.reconnect_account_id.is_none());
    Row {
        id: format!("connect-{}", vendor.as_str()),
        icon: vendor_icon(vendor).to_owned(),
        title: vendor_name(vendor).to_owned(),
        badge: None,
        subtitle: "Sign in with your account".to_owned(),
        connected: false,
        expanded: pending.is_some(),
        action: Some(if pending.is_some() {
            (ACTION_CANCEL, json!({}))
        } else {
            (ACTION_START, json!({ "vendor": vendor.as_str() }))
        }),
        hint: Some("Connect"),
        dot: None,
        panel: pending.map(|p| connect_panel(p, view.signin.error.as_deref())),
    }
}

fn connect_panel(pending: &PendingSignIn, error: Option<&str>) -> UiNode {
    let field = callback_field(&pending.attempt_id);
    let input = nodes::boxed(
        NodeStyle {
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![UiNode::TextInput {
            field_id: field.clone(),
            placeholder: "Paste the address or code".to_owned(),
            value: String::new(),
            icon: Some("key-round".to_owned()),
            shortcut_hint: None,
            masked: false,
            service: SERVICE.to_owned(),
            plugin_id: ID.to_owned(),
            submit_action: Some(ACTION_FINISH.to_owned()),
        }],
    );
    let copy = Action::new("signin-copy-link", "client.clipboard", "copy")
        .icon("copy")
        .label("Copy sign-in link")
        .variant(ButtonVariant::Secondary)
        .payload(json!({ "text": &pending.auth_url }))
        .build();
    let finish = Action::new("signin-finish", SERVICE, ACTION_FINISH)
        .label("Finish")
        .variant(ButtonVariant::Primary)
        .payload(json!({}))
        .fields(&[&field])
        .build();
    let steps = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![
            nodes::text(
                format!(
                    "Copy the sign-in link and open it in your browser. After you sign in to {}, paste the address you land on, or the code it shows, below.",
                    vendor_name(pending.vendor)
                ),
                TextSize::Xs,
                UiTone::Muted,
            ),
            nodes::row(8, vec![copy]),
        ],
    );
    let mut children = vec![
        steps,
        field_group("Address or code", None, nodes::row(8, vec![input, finish])),
    ];
    if let Some(error) = error {
        children.push(nodes::text(error, TextSize::Xs, UiTone::Danger));
    }
    nodes::boxed(expanded_panel_style(), children)
}

fn provider_group(heading: &str, items: Vec<Row>) -> UiNode {
    group(
        nodes::bold(heading, TextSize::Xs, UiTone::Muted),
        items.into_iter().map(provider_row).collect(),
    )
}

pub(crate) fn group(label: UiNode, items: Vec<UiNode>) -> UiNode {
    let mut rows = Vec::new();
    for (idx, row) in items.into_iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        rows.push(row);
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            ..NodeStyle::default()
        },
        vec![label, nodes::boxed(settings_group_style(), rows)],
    )
}

pub(crate) fn provider_row(mut row: Row) -> UiNode {
    let panel = row.panel.take();
    let mut blocks = vec![provider_row_header(row)];
    blocks.extend(panel);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            ..NodeStyle::default()
        },
        blocks,
    )
}

pub(crate) fn provider_icon_tile(icon: &str, connected: bool) -> UiNode {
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
        vec![nodes::icon(icon, 15, icon_tone)],
    )
}

fn provider_row_right(row: &Row) -> UiNode {
    let mut right = Vec::new();
    if let Some(hint) = row.hint {
        let hint = if row.expanded { "Cancel" } else { hint };
        right.push(nodes::text(hint, TextSize::Xs, UiTone::Muted));
    } else if let Some(tone) = row.dot {
        right.push(UiNode::StatusDot {
            tone,
            size: Some(6),
        });
    }
    if row.action.is_some() {
        let chevron = if row.expanded {
            "chevron-down"
        } else {
            "chevron-right"
        };
        right.push(nodes::icon(chevron, 14, UiTone::Muted));
    }
    nodes::row(8, right)
}

fn provider_row_header(row: Row) -> UiNode {
    let icon_tile = provider_icon_tile(&row.icon, row.connected);
    let right = provider_row_right(&row);
    let mut title_row = vec![nodes::bold(
        row.title.as_str(),
        TextSize::Sm,
        UiTone::Default,
    )];
    if let Some((label, tone)) = row.badge {
        title_row.push(nodes::badge(label, tone));
    }
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(8, title_row),
            nodes::text(row.subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let style = NodeStyle {
        axis: Axis::Horizontal,
        align: Some(Align::Center),
        justify: Some(Justify::Between),
        gap: Some(12),
        padding_x: Some(16),
        padding_y: Some(13),
        ..NodeStyle::default()
    };
    let children = vec![nodes::row(12, vec![icon_tile, info]), right];
    let Some((action_id, payload)) = row.action else {
        return nodes::boxed(style, children);
    };
    UiNode::Clickable {
        id: row.id,
        style,
        active: false,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: action_id.to_owned(),
        payload,
        children,
        context_menu: Vec::new(),
    }
}

pub(crate) fn expanded_panel_style() -> NodeStyle {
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

pub(crate) fn field_group(label: &str, hint: Option<String>, control: UiNode) -> UiNode {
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
