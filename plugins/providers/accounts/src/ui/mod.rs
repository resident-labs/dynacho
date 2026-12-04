pub(crate) mod actions;
pub(crate) mod panels;
pub(crate) mod providers;

pub(crate) use actions::handles;

use std::collections::HashMap;

use dyna_accounts_contracts::{
    self as contracts, AccountAction, AccountItem, AccountProvider, AccountState, PendingSignIn,
    ProviderCapability, SignInPendingRes, WindowStatus,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSurface, UiTone};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::quota::now_unix_secs;
use crate::quota::status::{format_retry_time, reading_windows};
use crate::store::{AccountRecord, PauseIdentity, StoredLimit};
use crate::{DynaAccountsPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const SHELL: &str = "service.ui.shell";
pub(crate) const SLOT: &str = "settings:dyna-accounts";
const SECTION_ID: &str = "accounts";
const PROVIDER_ID: &str = "dyna.accounts.settings";
const PRIORITY: i32 = 0;

pub(crate) const ACTION_SIGNIN_START: &str = "accounts.signin_start";
pub(crate) const ACTION_SIGNIN_FINISH: &str = "accounts.signin_finish";
pub(crate) const ACTION_SIGNIN_CANCEL: &str = "accounts.signin_cancel";
pub(crate) const ACTION_REMOVE_ASK: &str = "accounts.remove_ask";
pub(crate) const ACTION_REMOVE_KEEP: &str = "accounts.remove_keep";
pub(crate) const ACTION_REMOVE: &str = "accounts.remove";
pub(crate) const ACTION_SET_PREFERRED: &str = "accounts.set_preferred";
pub(crate) const ACTION_CLEAR_LIMIT: &str = "accounts.clear_limit";
pub(crate) const ACTION_RESUME_PAUSED: &str = "accounts.resume_paused";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourcePending {
    pub service: String,
    pub signin: PendingSignIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountRef {
    pub service: String,
    pub account_id: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AccountsUi {
    pub error: Option<String>,
    pub removing: Option<AccountRef>,
}

pub(crate) struct AccountsView {
    pub providers: Vec<AccountProvider>,
    pub accounts: Vec<AccountItem>,
    pub paused: HashMap<String, PauseIdentity>,
    pub pending: Option<SourcePending>,
    pub ui: AccountsUi,
}

pub(crate) fn surface(view: &AccountsView) -> UiSurface {
    wrap(providers::accounts_section(view))
}

pub(crate) fn wrap(root: UiNode) -> UiSurface {
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE_NAME.to_owned(),
        priority: PRIORITY,
        root,
    }
}

pub(crate) async fn register(ctx: &Context) {
    let section = json!({
        "id": SECTION_ID,
        "plugin_id": PLUGIN_ID,
        "label": "Accounts",
        "icon": "key-round",
        "slot": SLOT,
    });
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": PLUGIN_ID,
        "service": SERVICE_NAME,
        "slot": SLOT,
        "priority": PRIORITY,
    });
    for (method, body) in [
        ("register_settings_section", section),
        ("register_slot_provider", provider),
    ] {
        if let Ok(payload) = Payload::json(&body) {
            let _ = ctx.call_service(SHELL, method, payload).await;
        }
    }
}

impl DynaAccountsPlugin {
    pub(crate) fn accounts_ui(&self) -> AccountsUi {
        self.accounts_ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn update_accounts_ui(&self, change: impl FnOnce(&mut AccountsUi)) {
        change(&mut self.accounts_ui.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub(crate) async fn build_accounts_view(&self) -> AccountsView {
        let providers = self.registry.list().unwrap_or_default();
        let now = now_unix_secs();
        let records = self.store.list_accounts(None).unwrap_or_default();
        let mut paused = HashMap::new();
        let accounts = records
            .iter()
            .filter_map(|record| {
                let provider = providers.iter().find(|p| p.id == record.provider_id)?;
                if record.state == AccountState::Quarantined {
                    paused.insert(
                        record.id.clone(),
                        PauseIdentity {
                            updated_at: record.updated_at,
                            reason: record.reason.clone(),
                        },
                    );
                }
                Some(self.build_account_item(provider, record, now))
            })
            .collect();
        let pending = self.fetch_pending_signin().await;
        AccountsView {
            providers,
            accounts,
            paused,
            pending,
            ui: self.accounts_ui(),
        }
    }

    pub(crate) fn build_account_item(
        &self,
        provider: &AccountProvider,
        record: &AccountRecord,
        now: i64,
    ) -> AccountItem {
        let preferred_id = self
            .store
            .get_preference(&record.provider_id)
            .ok()
            .flatten();
        let active_limit = self
            .store
            .get_limit(&record.id)
            .ok()
            .flatten()
            .filter(|limit| limit.until > now);
        let usage = provider
            .capabilities
            .contains(&ProviderCapability::Usage)
            .then(|| {
                let reading = self.quota.get_reading(&record.id, now).ok().flatten();
                reading_windows(reading.as_ref(), now)
            });
        let (actions, state_detail) =
            item_actions_and_detail(provider, record, active_limit.as_ref(), now);
        AccountItem {
            id: record.id.clone(),
            provider_id: record.provider_id.clone(),
            label: record.label.clone(),
            identity: record.identity.clone(),
            state: record.state,
            state_detail,
            preferred: Some(preferred_id.as_deref() == Some(record.id.as_str())),
            serves: None,
            actions,
            usage,
        }
    }

    pub(crate) async fn fetch_pending_signin(&self) -> Option<SourcePending> {
        let ctx = self.ctx.get()?;
        let services = self.registry.unique_services().ok()?;
        for service in services {
            if let Ok(out) = ctx
                .call_service(&service, contracts::SIGNIN_PENDING, Payload::empty())
                .await
                && let Ok(res) = out.parse_json::<SignInPendingRes>()
                && let Some(signin) = res.pending
            {
                return Some(SourcePending { service, signin });
            }
        }
        None
    }
}

fn non_empty_reason(reason: Option<&str>) -> Option<String> {
    reason
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn limit_detail(limit: &StoredLimit, now: i64) -> String {
    let when = format_retry_time(limit.until, now);
    match limit
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(model) => format!("Quota reached ({model}) · eligible to try again {when}"),
        None => format!("Quota reached · eligible to try again {when}"),
    }
}

fn item_actions_and_detail(
    provider: &AccountProvider,
    record: &AccountRecord,
    active_limit: Option<&StoredLimit>,
    now: i64,
) -> (Vec<AccountAction>, Option<String>) {
    let mut actions = vec![AccountAction::Remove];
    if matches!(
        record.state,
        AccountState::SignInExpired | AccountState::Quarantined
    ) {
        actions.push(AccountAction::Reconnect);
    }
    let detail = match record.state {
        AccountState::Active => {
            if let Some(limit) = active_limit {
                actions.push(AccountAction::ClearLimit);
                Some(limit_detail(limit, now))
            } else {
                None
            }
        }
        AccountState::Staged => None,
        AccountState::SignInExpired => non_empty_reason(record.reason.as_deref())
            .or_else(|| Some("Sign-in expired".to_owned())),
        AccountState::Quarantined => non_empty_reason(record.reason.as_deref()).or_else(|| {
            Some(format!(
                "Paused after {} refused it. Try again or reconnect.",
                provider.name
            ))
        }),
    };
    (actions, detail)
}

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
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
    let windows = item.usage.as_deref().unwrap_or_default();
    if item.state == AccountState::Active && windows.iter().any(is_spent) {
        return ("Spent", UiTone::Warning);
    }
    match item.state {
        AccountState::Active => ("Active", UiTone::Success),
        AccountState::Staged => ("Setting up", UiTone::Muted),
        AccountState::Quarantined => ("Paused", UiTone::Warning),
        AccountState::SignInExpired => ("Signed out", UiTone::Danger),
    }
}

fn is_spent(window: &WindowStatus) -> bool {
    window.used_percent >= 100.0
}

impl DynaAccountsPlugin {
    pub(crate) async fn handle_render_ui(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RenderSlotReq = input.parse_json()?;
        if req.slot == SLOT {
            let view = self.build_accounts_view().await;
            return Payload::json(&surface(&view));
        }
        Err(KernelError::plugin(
            "unknown_slot",
            "unsupported UI slot for dyna.accounts",
        ))
    }

    pub(crate) async fn handle_ui_action(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: UiActionReq = input.parse_json()?;
        if handles(&req.action_id) {
            return Ok(self.handle_accounts_action(req).await);
        }
        Payload::json(&UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {}", req.action_id)),
            data: Value::Null,
        })
    }
}
