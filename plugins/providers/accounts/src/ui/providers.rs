use dyna_accounts_contracts::{
    AccountAction, AccountItem, AccountProvider, AccountState, AuthKind, ProviderCapability,
};
use dyna_ui_nodes::{self as nodes, Action, group, group_heading, icon_tile, section_title};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde_json::{Value, json};

use super::{
    ACTION_CLEAR_LIMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP, ACTION_RESUME_PAUSED,
    ACTION_SET_PREFERRED, ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_START, AccountRef, AccountsView,
    SourcePending, panels,
};
use crate::ui::item_badge;
use crate::{PLUGIN_ID as ID, SERVICE_NAME as SERVICE};

pub(crate) struct Row {
    pub id: String,
    pub icon: String,
    pub title: String,
    pub badge: Option<(String, UiTone)>,
    pub tags: Vec<String>,
    pub subtitle: String,
    pub connected: bool,
    pub expanded: bool,
    pub action: Option<(&'static str, Value)>,
    pub hint: Option<&'static str>,
    pub dot: Option<UiTone>,
    pub controls: Vec<UiNode>,
    pub trailing: Vec<UiNode>,
    pub panel: Option<UiNode>,
}

pub(super) fn accounts_section(view: &AccountsView) -> UiNode {
    let mut children = vec![section_title(
        "Accounts",
        "Sign in to your accounts or add OpenCode Go keys.",
    )];
    let pending = view.pending.as_ref();
    let connected: Vec<Row> = view
        .accounts
        .iter()
        .filter_map(|item| {
            let provider = view.providers.iter().find(|p| p.id == item.provider_id)?;
            Some(account_row(view, pending, provider, item))
        })
        .collect();
    let available: Vec<Row> = view
        .providers
        .iter()
        .map(|provider| connect_row(view, pending, provider))
        .collect();
    let panel_shown = connected.iter().chain(&available).any(|row| row.expanded);
    if !panel_shown && let Some(error) = &view.ui.error {
        children.push(nodes::text(error.as_str(), TextSize::Xs, UiTone::Danger));
    }
    if !connected.is_empty() {
        let heading = format!("CONNECTED · {}", connected.len());
        children.push(provider_group(&heading, connected));
    }
    if available.is_empty() {
        children.push(empty_providers_group());
    } else {
        children.push(provider_group("AVAILABLE", available));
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

fn empty_providers_group() -> UiNode {
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("No account providers installed", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Install a model or agent provider plugin to connect accounts here.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    let row = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        },
        vec![icon_tile("key-round", true), info],
    );
    group(group_heading("AVAILABLE"), vec![row])
}

fn takes_keys(provider: &AccountProvider) -> bool {
    provider.auth_kind == AuthKind::ApiKey
}

fn panel_for(view: &AccountsView, pending: &SourcePending) -> UiNode {
    panels::signin_panel(pending, view.ui.error.as_deref())
}

fn account_row(
    view: &AccountsView,
    pending: Option<&SourcePending>,
    provider: &AccountProvider,
    item: &AccountItem,
) -> Row {
    let reconnects = item.actions.contains(&AccountAction::Reconnect);
    let pending = pending.filter(|pending| {
        pending.service == provider.service
            && pending.signin.reconnect_account_id.as_deref() == Some(item.id.as_str())
    });
    let action = reconnects.then(|| match pending {
        Some(_) => (ACTION_SIGNIN_CANCEL, json!({})),
        None => (
            ACTION_SIGNIN_START,
            json!({
                "service": &provider.service,
                "provider_id": &provider.id,
                "reconnect_account_id": &item.id,
            }),
        ),
    });
    let (badge, tone) = item_badge(item);
    let (controls, trailing) = account_controls(view, provider, item);
    let hint = if takes_keys(provider) {
        "Replace key"
    } else {
        "Reconnect"
    };
    Row {
        id: format!("account-{}", item.id),
        icon: provider.icon.clone(),
        title: item.label.clone(),
        badge: Some((badge.to_owned(), tone)),
        tags: item.serves.clone().unwrap_or_default(),
        subtitle: item.state_detail.clone().unwrap_or_else(|| {
            let identity = item.identity.trim();
            if identity.is_empty() {
                provider.name.clone()
            } else {
                format!("{} · {identity}", provider.name)
            }
        }),
        connected: true,
        expanded: pending.is_some(),
        action,
        hint: reconnects.then_some(hint),
        dot: None,
        controls,
        trailing,
        panel: pending.map(|pending| panel_for(view, pending)),
    }
}

fn account_button(item: &AccountItem, name: &str, action_id: &str, payload: Value) -> Action {
    Action::new(
        ID,
        &format!("account-{}-{name}", item.id),
        SERVICE,
        action_id,
    )
    .payload(payload)
}

fn account_controls(
    view: &AccountsView,
    provider: &AccountProvider,
    item: &AccountItem,
) -> (Vec<UiNode>, Vec<UiNode>) {
    let target = json!({ "service": &provider.service, "account_id": &item.id });
    let removing = AccountRef {
        service: provider.service.clone(),
        account_id: item.id.clone(),
    };
    if view.ui.removing.as_ref() == Some(&removing) {
        let confirm = vec![
            account_button(item, "keep", ACTION_REMOVE_KEEP, json!({}))
                .label("Keep")
                .variant(ButtonVariant::Ghost)
                .build(),
            account_button(item, "remove", ACTION_REMOVE, json!({}))
                .icon("trash")
                .label("Remove")
                .variant(ButtonVariant::Danger)
                .build(),
        ];
        return (Vec::new(), confirm);
    }
    let controls: Vec<UiNode> = try_again_control(view, provider, item, &target)
        .into_iter()
        .collect();
    let mut trailing: Vec<UiNode> = preferred_control(provider, item, &target)
        .into_iter()
        .collect();
    if item.actions.contains(&AccountAction::Remove) {
        trailing.push(
            account_button(item, "remove-ask", ACTION_REMOVE_ASK, target)
                .icon("trash")
                .tooltip("Remove account")
                .variant(ButtonVariant::CompactIcon)
                .build(),
        );
    }
    (controls, trailing)
}

fn try_again_control(
    view: &AccountsView,
    provider: &AccountProvider,
    item: &AccountItem,
    target: &Value,
) -> Option<UiNode> {
    if let Some(pause) = view.paused.get(&item.id) {
        let resume_payload = json!({
            "service": &provider.service,
            "account_id": &item.id,
            "updated_at": pause.updated_at,
            "reason": &pause.reason,
        });
        return Some(
            account_button(item, "try-again", ACTION_RESUME_PAUSED, resume_payload)
                .icon("rotate-ccw")
                .label("Try again")
                .tooltip("Resume this account and make it eligible again")
                .variant(ButtonVariant::Secondary)
                .build(),
        );
    }
    item.actions.contains(&AccountAction::ClearLimit).then(|| {
        account_button(item, "try-again", ACTION_CLEAR_LIMIT, target.clone())
            .icon("rotate-ccw")
            .label("Try again")
            .tooltip("Make this account eligible to try again now")
            .variant(ButtonVariant::Secondary)
            .build()
    })
}

fn preferred_control(
    provider: &AccountProvider,
    item: &AccountItem,
    target: &Value,
) -> Option<UiNode> {
    let preferred = item.preferred.filter(|_| {
        provider
            .capabilities
            .contains(&ProviderCapability::Preferred)
    })?;
    if item.state != AccountState::Active && !preferred {
        return None;
    }
    let mut payload = target.clone();
    payload["preferred"] = json!(!preferred);
    let button = account_button(item, "prefer", ACTION_SET_PREFERRED, payload);
    Some(if preferred {
        button
            .icon("star")
            .label("Preferred")
            .tooltip("Stop preferring this account")
            .variant(ButtonVariant::Secondary)
            .build()
    } else {
        button
            .label("Prefer")
            .tooltip("Use this account first")
            .variant(ButtonVariant::Ghost)
            .build()
    })
}

fn connect_row(
    view: &AccountsView,
    pending: Option<&SourcePending>,
    provider: &AccountProvider,
) -> Row {
    let pending = pending.filter(|pending| {
        pending.service == provider.service
            && pending.signin.provider_id == provider.id
            && pending.signin.reconnect_account_id.is_none()
    });
    let keys = takes_keys(provider);
    Row {
        id: format!("connect-{}", provider.id),
        icon: provider.icon.clone(),
        title: provider.name.clone(),
        badge: None,
        tags: Vec::new(),
        subtitle: if keys {
            "Add an API key".to_owned()
        } else {
            "Sign in with your account".to_owned()
        },
        connected: false,
        expanded: pending.is_some(),
        action: Some(match pending {
            Some(_) => (ACTION_SIGNIN_CANCEL, json!({})),
            None => (
                ACTION_SIGNIN_START,
                json!({ "service": &provider.service, "provider_id": &provider.id }),
            ),
        }),
        hint: Some(if keys { "Add key" } else { "Connect" }),
        dot: None,
        controls: Vec::new(),
        trailing: Vec::new(),
        panel: pending.map(|pending| panel_for(view, pending)),
    }
}

fn provider_group(heading: &str, items: Vec<Row>) -> UiNode {
    group(
        group_heading(heading),
        items.into_iter().map(provider_row).collect(),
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

fn provider_row_right(row: &mut Row) -> UiNode {
    let mut right = std::mem::take(&mut row.controls);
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
    right.append(&mut row.trailing);
    nodes::row(8, right)
}

fn row_info(
    title: &str,
    badge: Option<(String, UiTone)>,
    tags: Vec<String>,
    subtitle: &str,
) -> UiNode {
    let mut title_row = vec![nodes::bold(title, TextSize::Sm, UiTone::Default)];
    if let Some((label, tone)) = badge {
        title_row.push(nodes::badge(label, tone));
    }
    title_row.extend(tags.into_iter().map(|tag| nodes::badge(tag, UiTone::Muted)));
    nodes::boxed(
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
    )
}

fn provider_row_header(mut row: Row) -> UiNode {
    let tile = icon_tile(&row.icon, !row.connected);
    let right = provider_row_right(&mut row);
    let info = row_info(
        &row.title,
        row.badge.take(),
        std::mem::take(&mut row.tags),
        &row.subtitle,
    );
    let (style, children) = if row.connected {
        let left = nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                align: Some(Align::Center),
                gap: Some(12),
                ..NodeStyle::default()
            },
            vec![tile, info],
        );
        let style = NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        };
        (style, vec![nodes::row(12, vec![left, UiNode::Spacer, right])])
    } else {
        let style = NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(16),
            padding_y: Some(13),
            ..NodeStyle::default()
        };
        (style, vec![nodes::row(12, vec![tile, info]), right])
    };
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
