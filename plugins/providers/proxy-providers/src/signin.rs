use crate::DynaModelPoolPlugin;
use crate::store::Vendor;

const OPENAI_ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3a4.5 4.5 0 0 1 4.1 2.7A4.5 4.5 0 0 1 20 10a4.5 4.5 0 0 1-1.9 3.7A4.5 4.5 0 0 1 16 20a4.5 4.5 0 0 1-4.1-2.7A4.5 4.5 0 0 1 8 20a4.5 4.5 0 0 1-4-4.5 4.5 4.5 0 0 1 1.9-3.7A4.5 4.5 0 0 1 8 4a4.5 4.5 0 0 1 4-1Z"/><polygon points="12 8.5 15 10.2 15 13.8 12 15.5 9 13.8 9 10.2"/></svg>"#;

const OPENCODE_GO_ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="3" width="16" height="18" rx="3"/><rect x="8.5" y="7.5" width="7" height="9" rx="1"/></svg>"#;

#[derive(Debug, Clone)]
pub(crate) struct PendingSignIn {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
    pub reconnect_account_id: Option<String>,
}

pub(crate) fn vendor_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Codex => "ChatGPT",
        Vendor::OpenCodeGo => "OpenCode Go",
    }
}

pub(crate) fn vendor_icon(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Codex => OPENAI_ICON,
        Vendor::OpenCodeGo => OPENCODE_GO_ICON,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_icons_are_inline_current_color_svgs() {
        for vendor in [Vendor::Codex, Vendor::OpenCodeGo] {
            let icon = vendor_icon(vendor);
            assert!(icon.starts_with("<svg "), "{vendor:?}: {icon}");
            assert!(icon.ends_with("</svg>"), "{vendor:?}: {icon}");
            assert!(
                icon.contains(r#"viewBox="0 0 24 24""#),
                "{vendor:?}: {icon}"
            );
            assert!(icon.contains("currentColor"), "{vendor:?}: {icon}");
        }
    }
}
