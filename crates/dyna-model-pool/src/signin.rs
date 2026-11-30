use nacho_contracts::ui::{ButtonVariant, UiActionReq, UiActionRes, UiNode, UiTone};
use nacho_kernel::{KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::oauth::{SignInStatusRes, StartSignInRes};
use crate::store::Vendor;
use crate::{DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME};

pub(crate) const ACTION_START: &str = "model_pool.signin_start";
pub(crate) const ACTION_FINISH: &str = "model_pool.signin_finish";
pub(crate) const ACTION_CANCEL: &str = "model_pool.signin_cancel";
const CALLBACK_FIELD: &str = "dyna_pool_callback";

fn callback_field(attempt_id: &str) -> String {
    format!("{CALLBACK_FIELD}.{attempt_id}")
}

#[derive(Debug, Clone)]
pub(crate) struct PendingSignIn {
    pub attempt_id: String,
    pub vendor: Vendor,
    pub auth_url: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SignInView {
    pub pending: Option<PendingSignIn>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StartPayload {
    vendor: Vendor,
}

#[derive(Debug, Default, Deserialize)]
struct FinishPayload {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    fields: std::collections::BTreeMap<String, String>,
}

fn vendor_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "Claude",
        Vendor::Codex => "ChatGPT",
    }
}

fn button(vendor: Vendor, view: &SignInView) -> UiNode {
    UiNode::ActionButton {
        id: format!("dyna.model-pool.signin-start.{}", vendor.as_str()),
        label: Some(format!("Add {}", vendor_name(vendor))),
        icon: None,
        tooltip: None,
        variant: ButtonVariant::Secondary,
        service: SERVICE_NAME.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        action_id: ACTION_START.to_owned(),
        payload: json!({ "vendor": vendor.as_str() }),
        field_ids: Vec::new(),
        disabled: view.pending.is_some(),
    }
}

fn pending_nodes(pending: &PendingSignIn) -> Vec<UiNode> {
    vec![
        UiNode::Text {
            value: format!(
                "Sign in to {}: open this link, sign in, then paste the address you land on, or the code, below.",
                vendor_name(pending.vendor)
            ),
            tone: UiTone::Default,
            bold: false,
        },
        UiNode::SelectableText {
            id: "dyna.model-pool.signin-url".to_owned(),
            value: pending.auth_url.clone(),
            size: Default::default(),
            tone: UiTone::Accent,
        },
        UiNode::Row {
            gap: 6,
            children: vec![
                UiNode::TextInput {
                    field_id: callback_field(&pending.attempt_id),
                    placeholder: "Paste the address or code".to_owned(),
                    value: String::new(),
                    icon: None,
                    shortcut_hint: None,
                    masked: false,
                    service: SERVICE_NAME.to_owned(),
                    plugin_id: PLUGIN_ID.to_owned(),
                    submit_action: Some(ACTION_FINISH.to_owned()),
                },
                UiNode::ActionButton {
                    id: "dyna.model-pool.signin-finish".to_owned(),
                    label: Some("Finish".to_owned()),
                    icon: None,
                    tooltip: None,
                    variant: ButtonVariant::Primary,
                    service: SERVICE_NAME.to_owned(),
                    plugin_id: PLUGIN_ID.to_owned(),
                    action_id: ACTION_FINISH.to_owned(),
                    payload: json!({}),
                    field_ids: vec![callback_field(&pending.attempt_id)],
                    disabled: false,
                },
                UiNode::ActionButton {
                    id: "dyna.model-pool.signin-cancel".to_owned(),
                    label: Some("Cancel".to_owned()),
                    icon: None,
                    tooltip: None,
                    variant: ButtonVariant::Ghost,
                    service: SERVICE_NAME.to_owned(),
                    plugin_id: PLUGIN_ID.to_owned(),
                    action_id: ACTION_CANCEL.to_owned(),
                    payload: json!({}),
                    field_ids: Vec::new(),
                    disabled: false,
                },
            ],
        },
    ]
}

pub(crate) fn nodes(view: &SignInView) -> Vec<UiNode> {
    let mut nodes = vec![UiNode::Row {
        gap: 6,
        children: vec![button(Vendor::Claude, view), button(Vendor::Codex, view)],
    }];
    if let Some(pending) = &view.pending {
        nodes.extend(pending_nodes(pending));
    }
    if let Some(error) = &view.error {
        nodes.push(UiNode::Text {
            value: error.clone(),
            tone: UiTone::Danger,
            bold: false,
        });
    }
    nodes
}

fn outcome(ok: bool, message: Option<String>) -> Payload {
    Payload::json(&UiActionRes {
        ok,
        message,
        data: Value::Null,
    })
    .unwrap_or_else(|_| Payload::empty())
}

impl DynaModelPoolPlugin {
    pub(crate) fn signin_view(&self) -> SignInView {
        self.signin.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_signin(&self, pending: Option<PendingSignIn>, error: Option<String>) {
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
            .handle_oauth_start(Payload::json(&json!({
                "vendor": start.vendor.as_str(),
                "label": label,
            })).map_err(|e| e.to_string())?)
            .await
            .and_then(|out| out.parse_json::<StartSignInRes>());
        match started {
            Ok(res) => {
                self.set_signin(
                    Some(PendingSignIn {
                        attempt_id: res.attempt_id,
                        vendor: start.vendor,
                        auth_url: res.auth_url,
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
            .or_else(|| finish.fields.get(&callback_field(&pending.attempt_id)).cloned())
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
                let message = format!("Sign-in failed: {error}");
                let retry = matches!(&error, KernelError::Plugin { code, .. } if code == "invalid");
                self.set_signin(retry.then_some(pending), Some(message.clone()));
                Err(message)
            }
        }
    }
}
