use dyna_accounts_contracts::{
    self as contracts, AccountAction, AccountItem, AccountProvider, AccountState,
    ProviderCapability, RefreshUsageReq, RefreshUsageRes, WindowStatus,
};
use dyna_ui_nodes::{self as nodes, Action, group, group_heading, icon_tile};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, OverflowMode, SurfaceBg, TextSize,
    UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::quota::now_unix_secs;
use crate::ui;
use crate::{DynaAccountsPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const SHELL: &str = "service.ui.shell";
const SHELL_PLUGIN_ID: &str = "nacho.ui.shell";
const SETTINGS_VIEW_TITLE: &str = "Settings";
const FALLBACK_SETTINGS_VIEW: &str = "settings";

pub(crate) const SLOT_HOME: &str = "home_cards";
const PROVIDER_ID: &str = "dyna.accounts.home-card";
pub(crate) const ACTION_REFRESH: &str = "accounts.refresh_usage";
pub(crate) const ACTION_OPEN_SETTINGS: &str = "accounts.open_settings";
const PRIORITY: i32 = 20;

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

#[derive(Debug, Deserialize)]
struct ShellView {
    id: String,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Default, Deserialize)]
struct ShellExtensionsRes {
    #[serde(default)]
    views: Vec<ShellView>,
}

pub(crate) struct CardAccount {
    pub icon: String,
    pub label: String,
    pub badge: (&'static str, UiTone),
    pub subtitle: String,
    pub windows: Vec<WindowStatus>,
    pub warning: Option<String>,
}

impl CardAccount {
    fn from_item(
        provider: &AccountProvider,
        item: &AccountItem,
        error_code: Option<&str>,
    ) -> Option<Self> {
        let windows = item.usage.clone()?;
        let warning = error_code.map(|code| usage_error(&provider.name, code));
        Some(Self {
            icon: provider.icon.clone(),
            label: item.label.clone(),
            badge: item_badge(item),
            subtitle: account_subtitle(provider, item, &windows, warning.is_some()),
            windows,
            warning,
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

fn account_subtitle(
    provider: &AccountProvider,
    item: &AccountItem,
    windows: &[WindowStatus],
    has_warning: bool,
) -> String {
    match item.state {
        AccountState::Quarantined => {
            format!("{} refused its sign-in · Reconnect in Settings", provider.name)
        }
        AccountState::SignInExpired => "Sign-in expired · Reconnect in Settings".to_owned(),
        AccountState::Active if windows.is_empty() && !has_warning => {
            format!("{} · No usage reading yet", provider.name)
        }
        _ => provider.name.clone(),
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

fn usage_error(provider_name: &str, code: &str) -> String {
    match code {
        "network_error" => format!("Couldn't reach {provider_name} for usage."),
        "invalid_grant" => "Sign-in expired. Reconnect it in Settings > Accounts.".to_owned(),
        "not_implemented" => "Usage isn't available for this account.".to_owned(),
        _ => format!("{provider_name} didn't return usage. Try Refresh later."),
    }
}

fn empty_node() -> UiNode {
    let add = Action::new(
        PLUGIN_ID,
        "dyna.accounts.add-account",
        SERVICE_NAME,
        ACTION_OPEN_SETTINGS,
    )
    .icon("plus")
    .label("Add account")
    .variant(ButtonVariant::Secondary)
    .payload(json!({}))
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
                "Add an account in Settings > Accounts to see its usage here.",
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
            "dyna.accounts.refresh-usage",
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

impl DynaAccountsPlugin {
    pub(crate) async fn handle_render_ui(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RenderSlotReq = input.parse_json()?;
        if req.slot == ui::SLOT {
            let view = self.build_accounts_view().await;
            return Payload::json(&ui::surface(&view));
        }
        if req.slot != SLOT_HOME {
            return Err(KernelError::plugin(
                "unknown_slot",
                "unsupported UI slot for dyna.accounts",
            ));
        }
        let now = now_unix_secs();
        let providers = self.registry.list()?;
        let errors = self.usage_errors();
        let records = self.store.list_accounts(None).unwrap_or_default();
        let cards: Vec<CardAccount> = records
            .iter()
            .filter_map(|record| {
                let provider = providers.iter().find(|p| p.id == record.provider_id)?;
                if !provider
                    .capabilities
                    .contains(&ProviderCapability::Usage)
                {
                    return None;
                }
                let item = self.build_account_item(provider, record, now);
                CardAccount::from_item(provider, &item, errors.get(&record.id).map(String::as_str))
            })
            .collect();
        Payload::json(&surface(&cards, now))
    }

    pub(crate) async fn handle_ui_action(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UiActionReq = input.parse_json()?;
        if ui::handles(&req.action_id) {
            return Ok(self.handle_accounts_action(req).await);
        }
        match req.action_id.as_str() {
            ACTION_REFRESH => self.handle_refresh_usage().await,
            ACTION_OPEN_SETTINGS => self.handle_open_settings().await,
            other => Payload::json(&UiActionRes {
                ok: false,
                message: Some(format!("unsupported action {other}")),
                data: Value::Null,
            }),
        }
    }

    async fn handle_refresh_usage(&self) -> Result<Payload, KernelError> {
        let Some(ctx) = self.ctx.get() else {
            return Ok(ui::actions::outcome(
                false,
                Some("Accounts service isn't running.".to_owned()),
            ));
        };
        let services = self.registry.usage_services()?;
        let records = self.store.list_accounts(None).unwrap_or_default();
        let mut first_error = None;
        for (service, provider_ids) in services {
            let account_ids: Vec<String> = records
                .iter()
                .filter(|r| {
                    r.state == AccountState::Active && provider_ids.contains(&r.provider_id)
                })
                .map(|r| r.id.clone())
                .collect();
            if account_ids.is_empty() {
                continue;
            }
            if let Some(err) = self.refresh_service_usage(&ctx, &service, account_ids).await
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }
        self.emit_ui_updated("accounts.usage").await;
        Payload::json(&UiActionRes {
            ok: first_error.is_none(),
            message: first_error,
            data: Value::Null,
        })
    }

    async fn refresh_service_usage(
        &self,
        ctx: &Context,
        service: &str,
        account_ids: Vec<String>,
    ) -> Option<String> {
        let req = RefreshUsageReq { account_ids };
        let Ok(payload) = Payload::json(&req) else {
            return None;
        };
        let Ok(out) = ctx
            .call_service(service, contracts::REFRESH_USAGE, payload)
            .await
        else {
            return Some(format!("Failed to refresh usage from {service}"));
        };
        let Ok(res) = out.parse_json::<RefreshUsageRes>() else {
            return Some(format!("Invalid usage response from {service}"));
        };
        let mut errors = self
            .usage_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in res.readings {
            let _ = self.quota.publish_reading(&entry.account_id, entry.reading);
            errors.remove(&entry.account_id);
        }
        let mut first_error = None;
        for err in res.errors {
            if first_error.is_none() {
                first_error = Some(err.code.clone());
            }
            errors.insert(err.account_id, err.code);
        }
        first_error
    }

    async fn handle_open_settings(&self) -> Result<Payload, KernelError> {
        let Some(ctx) = self.ctx.get() else {
            return Ok(ui::actions::outcome(
                false,
                Some("Accounts service isn't running.".to_owned()),
            ));
        };
        let view_id = resolve_settings_view(&ctx).await;
        let shell_req = UiActionReq {
            surface_id: PROVIDER_ID.to_owned(),
            plugin_id: SHELL_PLUGIN_ID.to_owned(),
            service: SHELL.to_owned(),
            action_id: "set_view".to_owned(),
            payload: json!({ "view": view_id }),
        };
        let ok = if let Ok(payload) = Payload::json(&shell_req) {
            ctx.call_service(SHELL, "ui_action", payload).await.is_ok()
        } else {
            false
        };
        Ok(ui::actions::outcome(ok, None))
    }
}

async fn resolve_settings_view(ctx: &Context) -> String {
    let Ok(out) = ctx
        .call_service(SHELL, "list_extensions", Payload::empty())
        .await
    else {
        return FALLBACK_SETTINGS_VIEW.to_owned();
    };
    let Ok(ext) = out.parse_json::<ShellExtensionsRes>() else {
        return FALLBACK_SETTINGS_VIEW.to_owned();
    };
    ext.views
        .into_iter()
        .find(|view| view.title == SETTINGS_VIEW_TITLE)
        .map_or_else(|| FALLBACK_SETTINGS_VIEW.to_owned(), |view| view.id)
}
