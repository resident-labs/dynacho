mod providers;

pub(crate) use providers::{Row, expanded_panel_style, provider_row, vendor_icon};

use nacho_contracts::ui::{UiNode, UiSurface};
use nacho_kernel::Context;
use nacho_kernel::Payload;
use serde_json::json;

use crate::api_keys::Summary;
use crate::home_card::SHELL;
use crate::signin::SignInView;
use crate::store::AccountSummary;
use crate::{PLUGIN_ID, SERVICE_NAME};

pub(crate) const SLOT: &str = "settings:dyna-model-pool";
const SECTION_ID: &str = "accounts";
const PROVIDER_ID: &str = "dyna.model-pool.accounts";
const PRIORITY: i32 = 0;

pub(crate) struct AccountsView {
    pub accounts: Vec<AccountSummary>,
    pub signin: SignInView,
    pub api: Summary,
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

