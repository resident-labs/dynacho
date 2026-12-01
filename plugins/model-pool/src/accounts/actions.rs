use std::collections::BTreeMap;

use dyna_accounts_contracts::{self as contracts, SignInStep};
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use super::panels::{input_field, label_field};
use super::{
    ACTION_CLEAR_LIMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP, ACTION_SET_PREFERRED,
    ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_FINISH, ACTION_SIGNIN_START, AccountRef, pending_signin,
};
use crate::signin::outcome;
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

const ACTIONS: [&str; 8] = [
    ACTION_SIGNIN_START,
    ACTION_SIGNIN_FINISH,
    ACTION_SIGNIN_CANCEL,
    ACTION_REMOVE_ASK,
    ACTION_REMOVE_KEEP,
    ACTION_REMOVE,
    ACTION_SET_PREFERRED,
    ACTION_CLEAR_LIMIT,
];

pub(crate) fn handles(action_id: &str) -> bool {
    ACTIONS.contains(&action_id)
}

#[derive(Deserialize)]
struct Start {
    service: String,
    provider_id: String,
    #[serde(default)]
    reconnect_account_id: Option<String>,
}

#[derive(Deserialize)]
struct Target {
    service: String,
    account_id: String,
}

#[derive(Deserialize)]
struct Preferred {
    service: String,
    account_id: String,
    preferred: bool,
}

#[derive(Default, Deserialize)]
struct Finish {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, String> {
    serde_json::from_value(payload).map_err(|error| format!("bad action payload: {error}"))
}

fn message(error: KernelError) -> String {
    match error {
        KernelError::Plugin { message, .. } => message,
        other => other.to_string(),
    }
}

impl DynaModelPoolPlugin {
    pub(crate) async fn handle_accounts_action(&self, req: UiActionReq) -> Payload {
        let result = self
            .apply_accounts_action(&req.action_id, req.payload)
            .await;
        let error = result.as_ref().err().cloned();
        self.update_accounts_ui(|ui| ui.error = error);
        self.usage.notify_ui().await;
        match result {
            Ok(()) => outcome(true, None),
            Err(message) => outcome(false, Some(message)),
        }
    }

    async fn apply_accounts_action(&self, action_id: &str, payload: Value) -> Result<(), String> {
        match action_id {
            ACTION_SIGNIN_START => self.ui_signin_start(parse(payload)?).await,
            ACTION_SIGNIN_FINISH => {
                self.ui_signin_finish(parse(payload).unwrap_or_default())
                    .await
            }
            ACTION_SIGNIN_CANCEL => {
                self.ui_signin_cancel().await;
                Ok(())
            }
            ACTION_REMOVE_ASK => {
                let target: Target = parse(payload)?;
                self.update_accounts_ui(|ui| {
                    ui.removing = Some(AccountRef {
                        service: target.service,
                        account_id: target.account_id,
                    });
                });
                Ok(())
            }
            ACTION_REMOVE_KEEP => {
                self.update_accounts_ui(|ui| ui.removing = None);
                Ok(())
            }
            ACTION_REMOVE => self.ui_remove().await,
            ACTION_SET_PREFERRED => {
                let pick: Preferred = parse(payload)?;
                let body = json!({ "account_id": pick.account_id, "preferred": pick.preferred });
                self.call_source(&pick.service, contracts::ACCOUNT_SET_PREFERRED, body)
                    .await
                    .map(drop)
            }
            ACTION_CLEAR_LIMIT => {
                let target: Target = parse(payload)?;
                let body = json!({ "account_id": target.account_id });
                self.call_source(&target.service, contracts::ACCOUNT_CLEAR_LIMIT, body)
                    .await
                    .map(drop)
            }
            other => Err(format!("unsupported action {other}")),
        }
    }

    async fn call_source(
        &self,
        service: &str,
        method: &str,
        body: Value,
    ) -> Result<Payload, String> {
        let input = Payload::json(&body).map_err(message)?;
        if service == SERVICE_NAME {
            return self
                .dispatch_account_source(method, input)
                .await
                .map_err(message);
        }
        let sources = self.registered_sources().map_err(message)?;
        if !sources.iter().any(|source| source == service) {
            return Err(format!("{service} is not an account source"));
        }
        let ctx = self
            .ctx
            .get()
            .ok_or_else(|| "The model pool isn't running.".to_owned())?;
        ctx.call_service(service, method, input)
            .await
            .map_err(message)
    }

    async fn ui_signin_start(&self, start: Start) -> Result<(), String> {
        self.ui_signin_cancel().await;
        self.update_accounts_ui(|ui| ui.removing = None);
        let body = json!({
            "provider_id": start.provider_id,
            "reconnect_account_id": start.reconnect_account_id,
        });
        self.call_source(&start.service, contracts::SIGNIN_START, body)
            .await
            .map(drop)
            .map_err(|error| format!("Could not start sign-in: {error}"))
    }

    async fn ui_signin_finish(&self, finish: Finish) -> Result<(), String> {
        let Some(pending) = pending_signin(&self.all_snapshots().await) else {
            return Err("No sign-in is in progress.".to_owned());
        };
        let attempt_id = pending.signin.attempt_id.clone();
        let input = finish
            .text
            .or_else(|| finish.fields.get(&input_field(&attempt_id)).cloned())
            .unwrap_or_default();
        let polls = matches!(pending.signin.step, SignInStep::BrowserPoll { .. });
        if input.trim().is_empty() && !polls {
            return Ok(());
        }
        let label = finish
            .fields
            .get(&label_field(&attempt_id))
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty());
        let body = json!({ "attempt_id": attempt_id, "input": input.trim(), "label": label });
        self.call_source(&pending.service, contracts::SIGNIN_FINISH, body)
            .await
            .map(drop)
    }

    async fn ui_signin_cancel(&self) {
        if let Some(pending) = pending_signin(&self.all_snapshots().await) {
            let body = json!({ "attempt_id": pending.signin.attempt_id });
            let _ = self
                .call_source(&pending.service, contracts::SIGNIN_CANCEL, body)
                .await;
        }
    }

    async fn ui_remove(&self) -> Result<(), String> {
        let Some(target) = self.accounts_ui().removing else {
            return Ok(());
        };
        self.update_accounts_ui(|ui| ui.removing = None);
        let body = json!({ "account_id": target.account_id });
        self.call_source(&target.service, contracts::ACCOUNT_REMOVE, body)
            .await
            .map(drop)
    }
}
