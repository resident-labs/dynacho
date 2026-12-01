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

pub(crate) fn vendor_icon(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "sparkles",
        Vendor::Codex => "message-circle",
        Vendor::OpenCodeGo => "key-round",
    }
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
