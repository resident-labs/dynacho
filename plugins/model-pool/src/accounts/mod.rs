mod actions;
mod panels;
mod providers;

pub(crate) use actions::handles;
#[cfg(test)]
pub(crate) use panels::input_field;
pub(crate) use providers::vendor_icon;

use dyna_accounts_contracts::{self as contracts, AccountsSnapshot, PendingSignIn};
use nacho_contracts::ui::{UiNode, UiSurface};
use nacho_kernel::Context;
use nacho_kernel::Payload;
use serde_json::json;

use crate::home_card::SHELL;
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const SLOT: &str = "settings:dyna-model-pool";
const SECTION_ID: &str = "accounts";
const PROVIDER_ID: &str = "dyna.model-pool.accounts";
const PRIORITY: i32 = 0;

pub(crate) const ACTION_SIGNIN_START: &str = "accounts.signin_start";
pub(crate) const ACTION_SIGNIN_FINISH: &str = "accounts.signin_finish";
pub(crate) const ACTION_SIGNIN_CANCEL: &str = "accounts.signin_cancel";
pub(crate) const ACTION_REMOVE_ASK: &str = "accounts.remove_ask";
pub(crate) const ACTION_REMOVE_KEEP: &str = "accounts.remove_keep";
pub(crate) const ACTION_REMOVE: &str = "accounts.remove";
pub(crate) const ACTION_SET_PREFERRED: &str = "accounts.set_preferred";
pub(crate) const ACTION_CLEAR_LIMIT: &str = "accounts.clear_limit";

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
    pub sources: Vec<AccountsSnapshot>,
    pub ui: AccountsUi,
}

pub(crate) fn pending_signin(sources: &[AccountsSnapshot]) -> Option<SourcePending> {
    sources.iter().find_map(|source| {
        let signin = source.pending_signin.clone()?;
        let provider = source
            .providers
            .iter()
            .find(|provider| provider.id == signin.provider_id)?;
        Some(SourcePending {
            service: provider.service.clone(),
            signin,
        })
    })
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

impl DynaModelPoolPlugin {
    pub(crate) fn accounts_ui(&self) -> AccountsUi {
        self.accounts_ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn update_accounts_ui(&self, change: impl FnOnce(&mut AccountsUi)) {
        change(&mut self.accounts_ui.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub(crate) async fn all_snapshots(&self) -> Vec<AccountsSnapshot> {
        let mut snapshots: Vec<AccountsSnapshot> =
            self.own_accounts_snapshot().ok().into_iter().collect();
        snapshots.extend(self.external_snapshots().await);
        snapshots
    }

    pub(crate) async fn external_snapshots(&self) -> Vec<AccountsSnapshot> {
        let mut snapshots = Vec::new();
        let (Some(ctx), Ok(sources)) = (self.ctx.get(), self.registered_sources()) else {
            return snapshots;
        };
        for source in sources {
            if let Ok(out) = ctx
                .call_service(&source, contracts::ACCOUNTS_SNAPSHOT, Payload::empty())
                .await
                && let Ok(snapshot) = out.parse_json::<AccountsSnapshot>()
            {
                snapshots.push(snapshot);
            }
        }
        snapshots
    }
}
