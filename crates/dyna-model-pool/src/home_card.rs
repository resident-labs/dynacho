use nacho_contracts::ui::{
    ButtonVariant, NodeStyle, UiActionReq, UiActionRes, UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::quota::now_unix_secs;
use crate::accounts::{self, AccountsView};
use crate::signin;
use crate::quota_status::{AccountQuota, WindowStatus};
use crate::store::AccountState;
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

fn text(value: String, tone: UiTone, bold: bool) -> UiNode {
    UiNode::Text { value, tone, bold }
}

pub(crate) fn state_tone(state: AccountState) -> UiTone {
    match state {
        AccountState::Active => UiTone::Success,
        AccountState::Staged => UiTone::Muted,
        AccountState::Quarantined => UiTone::Warning,
        AccountState::SignInExpired => UiTone::Danger,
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
    UiNode::Progress {
        value: used.round() as u32,
        max: 100,
        label: Some(format!(
            "{} {used:.0}%{}",
            window.name,
            reset_in(window.reset_at, now)
        )),
    }
}

fn account_node(account: &AccountQuota, now: i64) -> UiNode {
    let mut children = vec![UiNode::Row {
        gap: 6,
        children: vec![
            text(account.label.clone(), UiTone::Default, true),
            UiNode::Badge {
                label: account.state.as_str().to_owned(),
                tone: state_tone(account.state),
            },
        ],
    }];
    children.extend(account.windows.iter().map(|w| window_node(w, now)));
    if account.windows.is_empty() && account.state == AccountState::Active {
        children.push(text("no reading".to_owned(), UiTone::Muted, false));
    }
    if let Some(error) = &account.error {
        children.push(text(format!("usage unavailable: {error}"), UiTone::Warning, false));
    }
    UiNode::Column { gap: 4, children }
}

fn refresh_button() -> UiNode {
    UiNode::ActionButton {
        id: "dyna.model-pool.refresh-usage".to_owned(),
        label: Some("Refresh usage".to_owned()),
        icon: None,
        tooltip: None,
        variant: ButtonVariant::Secondary,
        service: SERVICE_NAME.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        action_id: ACTION_REFRESH.to_owned(),
        payload: json!({}),
        field_ids: Vec::new(),
        disabled: false,
    }
}

fn add_account_link() -> UiNode {
    UiNode::ActionButton {
        id: "dyna.model-pool.add-account".to_owned(),
        label: Some("Add an account".to_owned()),
        icon: None,
        tooltip: None,
        variant: ButtonVariant::Ghost,
        service: "service.ui.conversation".to_owned(),
        plugin_id: "nacho.ui.conversation".to_owned(),
        action_id: "set_settings_tab".to_owned(),
        payload: json!({ "tab": "accounts" }),
        field_ids: Vec::new(),
        disabled: false,
    }
}

pub(crate) fn surface(accounts: &[AccountQuota], now: i64) -> UiSurface {
    let children = if accounts.is_empty() {
        vec![UiNode::Row {
            gap: 8,
            children: vec![
                text("No model accounts yet".to_owned(), UiTone::Muted, false),
                UiNode::Spacer,
                add_account_link(),
            ],
        }]
    } else {
        let mut nodes: Vec<UiNode> = accounts.iter().map(|a| account_node(a, now)).collect();
        nodes.push(refresh_button());
        nodes
    };
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        priority: PRIORITY,
        root: UiNode::Card {
            title: Some("Model usage".to_owned()),
            tone: UiTone::Default,
            children: vec![UiNode::Box {
                style: NodeStyle::default(),
                children,
            }],
        },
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
