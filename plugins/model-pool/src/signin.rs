use nacho_contracts::ui::{UiActionReq, UiActionRes};
use nacho_kernel::{KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::DynaModelPoolPlugin;
use crate::oauth::{SignInStatusRes, StartSignInRes};
use crate::store::Vendor;

pub(crate) const ACTION_START: &str = "model_pool.signin_start";
pub(crate) const ACTION_FINISH: &str = "model_pool.signin_finish";
pub(crate) const ACTION_CANCEL: &str = "model_pool.signin_cancel";
const CALLBACK_FIELD: &str = "dyna_pool_callback";

pub(crate) fn callback_field(attempt_id: &str) -> String {
    format!("{CALLBACK_FIELD}.{attempt_id}")
}

#[derive(Debug, Clone)]
pub(crate) struct PendingSignIn {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
    pub reconnect_account_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SignInView {
    pub pending: Option<PendingSignIn>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StartPayload {
    vendor: Vendor,
    #[serde(default)]
    reconnect_account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FinishPayload {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    fields: std::collections::BTreeMap<String, String>,
}

pub(crate) fn vendor_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "Claude",
        Vendor::Codex => "ChatGPT",
        Vendor::OpenCodeGo => "OpenCode Go",
    }
}

fn finish_error(vendor: Vendor, error: &KernelError) -> String {
    let KernelError::Plugin { code, message } = error else {
        return format!("Sign-in failed: {error}");
    };
    match code.as_str() {
        "invalid" => "That address or code doesn't match this sign-in. Paste the whole address you land on after signing in from this link.".to_owned(),
        "oauth_error" => format!(
            "{} didn't accept that code. Codes work once, so sign in again from the link and paste the new address.",
            vendor_name(vendor)
        ),
        "expired" => "This sign-in expired. Connect again to get a new link.".to_owned(),
        "wrong_account" => "That's a different account from the one being reconnected. Reconnect and sign in with the same account.".to_owned(),
        _ => format!("Sign-in failed: {message}"),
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
    pub(crate) fn signin_view(&self) -> SignInView {
        self.signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_signin(&self, pending: Option<PendingSignIn>, error: Option<String>) {
        *self.signin.lock().unwrap_or_else(|e| e.into_inner()) = SignInView { pending, error };
    }

    pub(crate) async fn handle_signin_action(&self, req: UiActionReq) -> Payload {
        let previous = self.signin_view();
        let result = match req.action_id.as_str() {
            ACTION_START => self.signin_start(req.payload, previous.pending).await,
            ACTION_FINISH => self.signin_finish(req.payload, previous.pending).await,
            _ => {
                if let Some(pending) = previous.pending {
                    let _ = self.oauth.cancel_sign_in(&pending.attempt_id);
                }
                self.set_signin(None, None);
                Ok(())
            }
        };
        self.usage.notify_ui().await;
        match result {
            Ok(()) => outcome(true, None),
            Err(message) => outcome(false, Some(message)),
        }
    }

    async fn signin_start(
        &self,
        payload: Value,
        previous: Option<PendingSignIn>,
    ) -> Result<(), String> {
        if let Some(pending) = previous {
            let _ = self.oauth.cancel_sign_in(&pending.attempt_id);
        }
        let start: StartPayload = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        let existing = self
            .store
            .list_accounts(Some(start.vendor))
            .map_err(|e| e.to_string())?
            .len();
        let label = format!("{} {}", vendor_name(start.vendor), existing + 1);
        let started = self
            .handle_oauth_start(
                Payload::json(&json!({
                    "vendor": start.vendor.as_str(),
                    "label": label,
                    "reconnect_account_id": start.reconnect_account_id,
                }))
                .map_err(|e| e.to_string())?,
            )
            .await
            .and_then(|out| out.parse_json::<StartSignInRes>());
        match started {
            Ok(res) => {
                self.set_signin(
                    Some(PendingSignIn {
                        attempt_id: res.attempt_id,
                        vendor: start.vendor,
                        auth_url: res.auth_url,
                        reconnect_account_id: start.reconnect_account_id,
                    }),
                    None,
                );
                Ok(())
            }
            Err(error) => {
                let message = format!("Could not start sign-in: {error}");
                self.set_signin(None, Some(message.clone()));
                Err(message)
            }
        }
    }

    async fn signin_finish(
        &self,
        payload: Value,
        previous: Option<PendingSignIn>,
    ) -> Result<(), String> {
        let Some(pending) = previous else {
            self.set_signin(None, Some("No sign-in is in progress.".to_owned()));
            return Err("no sign-in in progress".to_owned());
        };
        let finish: FinishPayload = serde_json::from_value(payload).unwrap_or_default();
        let input = finish
            .text
            .or_else(|| {
                finish
                    .fields
                    .get(&callback_field(&pending.attempt_id))
                    .cloned()
            })
            .unwrap_or_default();
        if input.trim().is_empty() {
            return Ok(());
        }
        let body = Payload::json(&json!({
            "attempt_id": pending.attempt_id,
            "input": input.trim(),
        }))
        .map_err(|e| e.to_string())?;
        let done = self
            .handle_oauth_callback(body)
            .await
            .and_then(|out| out.parse_json::<SignInStatusRes>());
        match done {
            Ok(_) => {
                self.set_signin(None, None);
                Ok(())
            }
            Err(error) => {
                let message = finish_error(pending.vendor, &error);
                let retry = matches!(&error, KernelError::Plugin { code, .. } if code == "invalid" || code == "oauth_error");
                self.set_signin(retry.then_some(pending), Some(message.clone()));
                Err(message)
            }
        }
    }
}
