use nacho_contracts::ui::UiActionRes;
use nacho_kernel::Payload;
use serde_json::Value;

use crate::DynaModelPoolPlugin;
use crate::store::Vendor;

#[derive(Debug, Clone)]
pub(crate) struct PendingSignIn {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
    pub reconnect_account_id: Option<String>,
}

pub(crate) fn vendor_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "Claude",
        Vendor::Codex => "ChatGPT",
        Vendor::OpenCodeGo => "OpenCode Go",
    }
}

pub(crate) fn outcome(ok: bool, message: Option<String>) -> Payload {
    Payload::json(&UiActionRes {
        ok,
        message,
        data: Value::Null,
    })
    .unwrap_or_else(|_| Payload::empty())
}

impl DynaModelPoolPlugin {
    pub(crate) fn oauth_signin(&self) -> Option<PendingSignIn> {
        self.signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_oauth_signin(&self, pending: Option<PendingSignIn>) {
        *self.signin.lock().unwrap_or_else(|e| e.into_inner()) = pending;
    }
}
