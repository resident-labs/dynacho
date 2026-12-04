use std::collections::BTreeMap;

use dyna_accounts_contracts::{self as contracts, AccountState, SignInStep};
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use nacho_kernel::{KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use super::panels::{input_field, label_field};
use super::{
    ACTION_CLEAR_LIMIT, ACTION_REMOVE, ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP, ACTION_RESUME_PAUSED,
    ACTION_SET_PREFERRED, ACTION_SIGNIN_CANCEL, ACTION_SIGNIN_FINISH, ACTION_SIGNIN_START,
    AccountRef,
};
use crate::DynaAccountsPlugin;
use crate::quota::now_unix_secs;
use crate::store::PauseIdentity;

const ACTIONS: [&str; 9] = [
    ACTION_SIGNIN_START,
    ACTION_SIGNIN_FINISH,
    ACTION_SIGNIN_CANCEL,
    ACTION_REMOVE_ASK,
    ACTION_REMOVE_KEEP,
    ACTION_REMOVE,
    ACTION_SET_PREFERRED,
    ACTION_CLEAR_LIMIT,
    ACTION_RESUME_PAUSED,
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
    account_id: String,
    preferred: bool,
}

#[derive(Deserialize)]
struct ResumePaused {
    account_id: String,
    updated_at: i64,
    #[serde(default)]
    reason: Option<String>,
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

pub(crate) fn outcome(ok: bool, message: Option<String>) -> Payload {
    Payload::json(&UiActionRes {
        ok,
        message,
        data: Value::Null,
    })
    .unwrap_or_else(|_| Payload::empty())
}

impl DynaAccountsPlugin {
    pub(crate) async fn handle_accounts_action(&self, req: UiActionReq) -> Payload {
        let result = self
            .apply_accounts_action(&req.action_id, req.payload)
            .await;
        let error = result.as_ref().err().cloned();
        self.update_accounts_ui(|ui| ui.error = error);
        self.emit_ui_updated("accounts.action").await;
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
            ACTION_SET_PREFERRED => self.ui_set_preferred(parse(payload)?).await,
            ACTION_CLEAR_LIMIT => self.ui_clear_limit(parse(payload)?).await,
            ACTION_RESUME_PAUSED => self.ui_resume_paused(parse(payload)?).await,
            other => Err(format!("unsupported action {other}")),
        }
    }

    async fn call_provider_service(
        &self,
        service: &str,
        method: &str,
        body: Value,
    ) -> Result<Payload, String> {
        let services = self.registry.unique_services().map_err(message)?;
        if !services.iter().any(|registered| registered == service) {
            return Err(format!("{service} is not a registered account provider"));
        }
        let ctx = self
            .ctx
            .get()
            .ok_or_else(|| "Accounts service isn't running.".to_owned())?;
        let input = Payload::json(&body).map_err(message)?;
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
        self.call_provider_service(&start.service, contracts::SIGNIN_START, body)
            .await
            .map(drop)
            .map_err(|error| format!("Could not start sign-in: {error}"))
    }

    async fn ui_signin_finish(&self, finish: Finish) -> Result<(), String> {
        let Some(pending) = self.fetch_pending_signin().await else {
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
        self.call_provider_service(&pending.service, contracts::SIGNIN_FINISH, body)
            .await
            .map(drop)
    }

    async fn ui_signin_cancel(&self) {
        if let Some(pending) = self.fetch_pending_signin().await {
            let body = json!({ "attempt_id": pending.signin.attempt_id });
            let _ = self
                .call_provider_service(&pending.service, contracts::SIGNIN_CANCEL, body)
                .await;
        }
    }

    async fn ui_remove(&self) -> Result<(), String> {
        let Some(target) = self.accounts_ui().removing else {
            return Ok(());
        };
        self.update_accounts_ui(|ui| ui.removing = None);
        self.remove_account_internal(&target.account_id)
            .await
            .map_err(message)
    }

    async fn ui_set_preferred(&self, pick: Preferred) -> Result<(), String> {
        self.set_preferred_internal(&pick.account_id, pick.preferred)
            .await
            .map_err(message)
    }

    async fn ui_clear_limit(&self, target: Target) -> Result<(), String> {
        let Some(account) = self
            .store
            .get_account(&target.account_id)
            .map_err(|err| err.to_string())?
        else {
            return Err(format!("Account '{}' was not found.", target.account_id));
        };
        match account.state {
            AccountState::Active => self
                .clear_limit_internal(&target.account_id)
                .await
                .map_err(message),
            AccountState::Quarantined => Err(
                "This account is paused. Review its status and use Try again to resume it."
                    .to_owned(),
            ),
            AccountState::SignInExpired => {
                Err("This account is signed out. Reconnect to resume.".to_owned())
            }
            AccountState::Staged => Err("This account is still being set up.".to_owned()),
        }
    }

    async fn ui_resume_paused(&self, resume: ResumePaused) -> Result<(), String> {
        let expected = PauseIdentity {
            updated_at: resume.updated_at,
            reason: resume.reason,
        };
        self.quota
            .resume_quarantined(&resume.account_id, &expected, now_unix_secs())
            .await
            .map(|_| ())
            .map_err(|err| match err {
                crate::quota::QuotaError::Store(store_err) => store_err.to_string(),
                other => other.to_string(),
            })
    }
}
