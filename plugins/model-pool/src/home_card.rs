use dyna_ui_nodes::{self as nodes, Action, group, group_heading, icon_tile};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, OverflowMode, SurfaceBg, TextSize,
    UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use dyna_accounts_contracts::{AccountAction, AccountItem, AccountProvider, AccountState};

use crate::account_sources::map_state;
use crate::accounts;
use crate::quota::now_unix_secs;
use crate::quota_status::{AccountQuota, WindowStatus};
use crate::signin::vendor_name;
use crate::store::{AccountState as StoreState, Vendor};
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const SHELL: &str = "service.ui.shell";
const SLOT_HOME: &str = "home_cards";
const PROVIDER_ID: &str = "dyna.model-pool.home-card";
const ACTION_REFRESH: &str = "model_pool.refresh_usage";
const PRIORITY: i32 = 20;

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

pub(crate) struct CardAccount {
    pub icon: String,
    pub label: String,
    pub badge: (&'static str, UiTone),
    pub subtitle: String,
    pub windows: Vec<WindowStatus>,
    pub warning: Option<String>,
}

impl From<&AccountQuota> for CardAccount {
    fn from(account: &AccountQuota) -> Self {
        Self {
            icon: accounts::vendor_icon(account.vendor).to_owned(),
            label: account.label.clone(),
            badge: state_badge(map_state(account.state), &account.windows),
            subtitle: account_subtitle(account),
            windows: account.windows.clone(),
            warning: account
                .error
                .as_deref()
                .map(|error| usage_error(account.vendor, error)),
        }
    }
}

impl CardAccount {
    fn from_item(provider: &AccountProvider, item: &AccountItem) -> Option<Self> {
        Some(Self {
            icon: provider.icon.clone(),
            label: item.label.clone(),
            badge: item_badge(item),
            subtitle: item
                .state_detail
                .clone()
                .unwrap_or_else(|| provider.name.clone()),
            windows: item.usage.clone()?,
            warning: None,
        })
    }
}

pub(crate) async fn register(ctx: &Context) {
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": PLUGIN_ID,
        "service": SERVICE_NAME,
        "slot": SLOT_HOME,
        "priority": PRIORITY,
    });
    if let Ok(payload) = Payload::json(&provider) {
        let _ = ctx
            .call_service(SHELL, "register_slot_provider", payload)
            .await;
    }
}

pub(crate) async fn unregister(ctx: &Context) {
    if let Ok(payload) = Payload::json(&json!({ "plugin_id": PLUGIN_ID })) {
        let _ = ctx.call_service(SHELL, "unregister_plugin", payload).await;
    }
}

pub(crate) fn item_badge(item: &AccountItem) -> (&'static str, UiTone) {
    if item.state == AccountState::Active && item.actions.contains(&AccountAction::ClearLimit) {
        return ("Limited", UiTone::Warning);
    }
    state_badge(item.state, item.usage.as_deref().unwrap_or_default())
}

fn state_badge(state: AccountState, windows: &[WindowStatus]) -> (&'static str, UiTone) {
    if state == AccountState::Active && windows.iter().any(spent) {
        return ("Spent", UiTone::Warning);
    }
    (state_label(state), state_tone(state))
}

fn spent(window: &WindowStatus) -> bool {
    window.used_percent >= 100.0
}

fn state_tone(state: AccountState) -> UiTone {
    match state {
        AccountState::Active => UiTone::Success,
        AccountState::Staged => UiTone::Muted,
        AccountState::Quarantined => UiTone::Warning,
        AccountState::SignInExpired => UiTone::Danger,
    }
}

fn state_label(state: AccountState) -> &'static str {
    match state {
        AccountState::Active => "Active",
        AccountState::Staged => "Setting up",
        AccountState::Quarantined => "Paused",
        AccountState::SignInExpired => "Signed out",
    }
}

fn reset_in(reset_at: Option<i64>, now: i64) -> String {
    let Some(reset_at) = reset_at else {
        return String::new();
    };
    let secs = reset_at.saturating_sub(now).max(0);
    let (days, hours, minutes) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    let span = match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    };
    format!(" · resets in {span}")
}

fn window_node(window: &WindowStatus, now: i64) -> UiNode {
    let used = window.used_percent.clamp(0.0, 100.0);
    let mut name = window.name.clone();
    if let Some(first) = name.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    let resets = reset_in(window.reset_at, now);
    if spent(window) {
        return spent_window(format!("{name} · limit reached{resets}"));
    }
    UiNode::Progress {
        value: used.round() as u32,
        max: 100,
        label: Some(format!("{name}{resets}")),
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

fn account_subtitle(account: &AccountQuota) -> String {
    let name = vendor_name(account.vendor);
    match account.state {
        StoreState::Quarantined => format!("{name} refused its sign-in · Reconnect in Settings"),
        StoreState::SignInExpired => "Sign-in expired · Reconnect in Settings".to_owned(),
        StoreState::Active if account.windows.is_empty() && account.error.is_none() => {
            format!("{name} · No usage reading yet")
        }
        _ => name.to_owned(),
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

fn account_node(account: &CardAccount, now: i64) -> UiNode {
    let (badge, tone) = account.badge;
    let title = nodes::row(
        8,
        vec![
            nodes::bold(account.label.as_str(), TextSize::Sm, UiTone::Default),
            nodes::badge(badge, tone),
        ],
    );
    let header = vertical(
        2,
        vec![
            title,
            nodes::text(account.subtitle.as_str(), TextSize::Xs, UiTone::Muted),
        ],
    );
    let mut details: Vec<UiNode> = account
        .windows
        .iter()
        .map(|w| window_node(w, now))
        .collect();
    if let Some(warning) = &account.warning {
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
        vec![icon_tile(&account.icon, false), info],
    )
}

fn usage_error(vendor: Vendor, code: &str) -> String {
    let name = vendor_name(vendor);
    match code {
        "network_error" => format!("Couldn't reach {name} for usage."),
        "invalid_grant" => "Sign-in expired. Reconnect it in Settings > Accounts.".to_owned(),
        "not_implemented" => "Usage isn't available for this account.".to_owned(),
        _ => format!("{name} didn't return usage. Try Refresh later."),
    }
}

fn empty_node() -> UiNode {
    let add = Action::new(
        "dyna.ui",
        "dyna.model-pool.add-account",
        "service.dyna_ui",
        "ui.set_settings_tab",
    )
    .icon("plus")
    .label("Add account")
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "tab": "accounts" }))
    .build();
    let info = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::bold("No model accounts yet", TextSize::Sm, UiTone::Default),
            nodes::text(
                "Add a Claude, ChatGPT, or OpenCode Go account to see its usage here.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        row_style(Align::Center),
        vec![icon_tile("key-round", true), info, add],
    )
}

pub(crate) fn surface(accounts: &[CardAccount], now: i64) -> UiSurface {
    let label = group_heading("MODEL USAGE");
    let root = if accounts.is_empty() {
        group(label, vec![empty_node()])
    } else {
        let refresh = Action::new(
            PLUGIN_ID,
            "dyna.model-pool.refresh-usage",
            SERVICE_NAME,
            ACTION_REFRESH,
        )
        .icon("refresh-cw")
        .tooltip("Refresh usage")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({}))
        .build();
        let heading = nodes::boxed(
            NodeStyle {
                axis: Axis::Horizontal,
                height: Some(16),
                align: Some(Align::Center),
                justify: Some(Justify::Between),
                overflow: Some(OverflowMode::Visible),
                ..NodeStyle::default()
            },
            vec![label, refresh],
        );
        group(
            heading,
            accounts.iter().map(|a| account_node(a, now)).collect(),
        )
    };
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        priority: PRIORITY,
        root,
    }
}

impl DynaModelPoolPlugin {
    pub(crate) async fn handle_render_ui(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RenderSlotReq = input.parse_json()?;
        if req.slot == accounts::SLOT {
            return Payload::json(&accounts::surface(&accounts::AccountsView {
                sources: self.all_snapshots().await,
                ui: self.accounts_ui(),
            }));
        }
        if req.slot != SLOT_HOME {
            return Err(KernelError::plugin(
                "unknown_slot",
                "unsupported UI slot for dyna.model-pool",
            ));
        }
        let mut cards: Vec<CardAccount> = self
            .quota_status(false)
            .await?
            .iter()
            .map(CardAccount::from)
            .collect();
        for snapshot in self.external_snapshots().await {
            cards.extend(snapshot.accounts.iter().filter_map(|item| {
                let provider = snapshot
                    .providers
                    .iter()
                    .find(|provider| provider.id == item.provider_id)?;
                CardAccount::from_item(provider, item)
            }));
        }
        Payload::json(&surface(&cards, now_unix_secs()))
    }

    pub(crate) async fn handle_ui_action(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UiActionReq = input.parse_json()?;
        if accounts::handles(&req.action_id) {
            return Ok(self.handle_accounts_action(req).await);
        }
        if req.action_id != ACTION_REFRESH {
            return Payload::json(&UiActionRes {
                ok: false,
                message: Some(format!("unsupported action {}", req.action_id)),
                data: Value::Null,
            });
        }
        let accounts = self.quota_status(true).await?;
        let failure = accounts.iter().find_map(|a| a.error.clone());
        Payload::json(&UiActionRes {
            ok: failure.is_none(),
            message: failure,
            data: Value::Null,
        })
    }
}
