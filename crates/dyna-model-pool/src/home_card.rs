use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, OverflowMode, TextSize, UiActionReq,
    UiActionRes, UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::accounts::nodes::{self, Action};
use crate::accounts::{self, AccountsView};
use crate::quota::now_unix_secs;
use crate::quota_status::{AccountQuota, WindowStatus};
use crate::signin::{self, vendor_name};
use crate::store::{AccountState, Vendor};
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const SHELL: &str = "service.ui.shell";
const SLOT_HOME: &str = "dyna.home";
const PROVIDER_ID: &str = "dyna.model-pool.home-card";
const ACTION_REFRESH: &str = "model_pool.refresh_usage";
const PRIORITY: i32 = 20;

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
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

pub(crate) fn state_tone(state: AccountState) -> UiTone {
    match state {
        AccountState::Active => UiTone::Success,
        AccountState::Staged => UiTone::Muted,
        AccountState::Quarantined => UiTone::Warning,
        AccountState::SignInExpired => UiTone::Danger,
    }
}

pub(crate) fn state_label(state: AccountState) -> &'static str {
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
    UiNode::Progress {
        value: used.round() as u32,
        max: 100,
        label: Some(format!("{name}{}", reset_in(window.reset_at, now))),
    }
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
        AccountState::Quarantined => format!("{name} refused its sign-in · Reconnect in Settings"),
        AccountState::SignInExpired => "Sign-in expired · Reconnect in Settings".to_owned(),
        AccountState::Active if account.windows.is_empty() && account.error.is_none() => {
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

fn account_node(account: &AccountQuota, now: i64) -> UiNode {
    let title = nodes::row(
        8,
        vec![
            nodes::bold(account.label.as_str(), TextSize::Sm, UiTone::Default),
            nodes::badge(state_label(account.state), state_tone(account.state)),
        ],
    );
    let header = vertical(
        2,
        vec![
            title,
            nodes::text(account_subtitle(account), TextSize::Xs, UiTone::Muted),
        ],
    );
    let mut details: Vec<UiNode> = account
        .windows
        .iter()
        .map(|w| window_node(w, now))
        .collect();
    if let Some(error) = &account.error {
        details.push(nodes::text(
            usage_error(account.vendor, error),
            TextSize::Xs,
            UiTone::Warning,
        ));
    }
    let info = if details.is_empty() {
        header
    } else {
        vertical(12, vec![header, vertical(8, details)])
    };
    let align = if account.windows.is_empty() && account.error.is_none() {
        Align::Center
    } else {
        Align::Start
    };
    nodes::boxed(
        row_style(align),
        vec![
            accounts::provider_icon_tile(accounts::vendor_icon(account.vendor), true),
            info,
        ],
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
        "dyna.model-pool.add-account",
        "service.ui.conversation",
        "set_settings_tab",
    )
    .icon("plus")
    .label("Add account")
    .variant(ButtonVariant::Secondary)
    .payload(json!({ "tab": "accounts" }))
    .plugin_id("nacho.ui.conversation")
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
                "Add a Claude or ChatGPT account to see its usage here.",
                TextSize::Xs,
                UiTone::Muted,
            ),
        ],
    );
    nodes::boxed(
        row_style(Align::Center),
        vec![accounts::provider_icon_tile("key-round", false), info, add],
    )
}

pub(crate) fn surface(accounts: &[AccountQuota], now: i64) -> UiSurface {
    let label = nodes::bold("MODEL USAGE", TextSize::Xs, UiTone::Muted);
    let root = if accounts.is_empty() {
        accounts::group(label, vec![empty_node()])
    } else {
        let refresh = Action::new(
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
        accounts::group(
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
            let summaries = self
                .store
                .list_summaries(None)
                .map_err(crate::store_to_kernel_err)?;
            return Payload::json(&accounts::surface(&AccountsView {
                accounts: summaries,
                signin: self.signin_view(),
            }));
        }
        if req.slot != SLOT_HOME {
            return Err(KernelError::plugin(
                "unknown_slot",
                "unsupported UI slot for dyna.model-pool",
            ));
        }
        let accounts = self.quota_status(false).await?;
        Payload::json(&surface(&accounts, now_unix_secs()))
    }

    pub(crate) async fn handle_ui_action(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UiActionReq = input.parse_json()?;
        if matches!(
            req.action_id.as_str(),
            signin::ACTION_START | signin::ACTION_FINISH | signin::ACTION_CANCEL
        ) {
            return Ok(self.handle_signin_action(req).await);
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
