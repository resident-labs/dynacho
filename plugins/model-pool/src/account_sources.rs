use dyna_accounts_contracts as contracts;
use nacho_kernel::{KernelError, Payload};
use serde::Deserialize;
use serde_json::json;

use crate::accounts::vendor_icon;
use crate::oauth::{SignInStatusRes, StartSignInRes, generate_opaque_id};
use crate::quota::now_unix_secs;
use crate::quota_status::reading_windows;
use crate::signin::{PendingSignIn as OAuthPendingSignIn, vendor_name};
use crate::store::{AccountRecord, AccountState as StoreAccountState, StoreError, Vendor};
use crate::vendor::opencode_go::OPENCODE_GO_SERVICE;
use crate::{DynaModelPoolPlugin, SERVICE_NAME, oauth_to_kernel_err, store_to_kernel_err};

#[derive(Debug, Clone)]
pub(crate) struct PendingKeySignIn {
    pub attempt_id: String,
    pub reconnect_account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ProviderModelsRes {
    #[serde(default)]
    models: Vec<String>,
}

pub(crate) fn provider_id(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "anthropic",
        Vendor::Codex => "openai",
        Vendor::OpenCodeGo => "opencode-go",
    }
}

pub(crate) fn provider_id_to_vendor(id: &str) -> Result<Vendor, KernelError> {
    match id.trim() {
        "anthropic" => Ok(Vendor::Claude),
        "openai" => Ok(Vendor::Codex),
        "opencode-go" => Ok(Vendor::OpenCodeGo),
        other => Err(KernelError::plugin(
            "unknown_provider",
            format!("unknown provider '{other}'"),
        )),
    }
}

fn pool_provider(vendor: Vendor) -> contracts::AccountProvider {
    contracts::AccountProvider {
        id: provider_id(vendor).to_owned(),
        name: vendor_name(vendor).to_owned(),
        icon: vendor_icon(vendor).to_owned(),
        service: SERVICE_NAME.to_owned(),
        runtime_id: None,
        auth_kind: if vendor == Vendor::OpenCodeGo {
            contracts::AuthKind::ApiKey
        } else {
            contracts::AuthKind::SignIn
        },
        capabilities: vec![
            contracts::ProviderCapability::Usage,
            contracts::ProviderCapability::Preferred,
        ],
    }
}

fn pool_providers() -> Vec<contracts::AccountProvider> {
    [Vendor::Claude, Vendor::Codex, Vendor::OpenCodeGo]
        .into_iter()
        .map(pool_provider)
        .collect()
}

pub(crate) fn map_state(state: StoreAccountState) -> contracts::AccountState {
    match state {
        StoreAccountState::Active => contracts::AccountState::Active,
        StoreAccountState::SignInExpired => contracts::AccountState::SignInExpired,
        StoreAccountState::Quarantined => contracts::AccountState::Quarantined,
        StoreAccountState::Staged => contracts::AccountState::Staged,
    }
}

fn state_detail(vendor: Vendor, state: StoreAccountState) -> Option<String> {
    match state {
        StoreAccountState::Active | StoreAccountState::Staged => None,
        StoreAccountState::SignInExpired => Some("Sign-in expired".to_owned()),
        StoreAccountState::Quarantined => Some(format!(
            "Paused after {} refused it. Reconnect to resume.",
            vendor_name(vendor)
        )),
    }
}

fn account_actions(state: StoreAccountState) -> Vec<contracts::AccountAction> {
    let mut actions = vec![contracts::AccountAction::Remove];
    if matches!(
        state,
        StoreAccountState::SignInExpired | StoreAccountState::Quarantined
    ) {
        actions.push(contracts::AccountAction::Reconnect);
    }
    actions
}

fn oauth_pending_signin(
    attempt_id: String,
    vendor: Vendor,
    auth_url: String,
    reconnect_account_id: Option<String>,
) -> contracts::PendingSignIn {
    contracts::PendingSignIn {
        attempt_id,
        provider_id: provider_id(vendor).to_owned(),
        reconnect_account_id,
        step: contracts::SignInStep::OAuthLink {
            auth_url,
            instructions: format!(
                "Copy the sign-in link and open it in your browser. After you sign in to {}, paste the address you land on, or the code it shows, below.",
                vendor_name(vendor)
            ),
            placeholder: "Paste the address or code".to_owned(),
        },
    }
}

fn finish_error(vendor: Option<Vendor>, error: KernelError) -> KernelError {
    let (code, message) = match error {
        KernelError::Plugin { code, message } => (code, message),
        other => return other,
    };
    let name = vendor.map_or("The provider", vendor_name);
    let friendly = match code.as_str() {
        "invalid" => "That address or code doesn't match this sign-in. Paste the whole address you land on after signing in from this link.".to_owned(),
        "oauth_error" => format!(
            "{name} didn't accept that code. Codes work once, so sign in again from the link and paste the new address."
        ),
        "expired" => "This sign-in expired. Connect again to get a new link.".to_owned(),
        "wrong_account" => "That's a different account from the one being reconnected. Reconnect and sign in with the same account.".to_owned(),
        _ => format!("Sign-in failed: {message}"),
    };
    KernelError::plugin(code, friendly)
}

fn key_pending_signin(pending: &PendingKeySignIn) -> contracts::PendingSignIn {
    contracts::PendingSignIn {
        attempt_id: pending.attempt_id.clone(),
        provider_id: provider_id(Vendor::OpenCodeGo).to_owned(),
        reconnect_account_id: pending.reconnect_account_id.clone(),
        step: contracts::SignInStep::ApiKey {
            instructions:
                "Paste an OpenCode Go API key. It is checked against OpenCode Go before saving."
                    .to_owned(),
            placeholder: "Paste OpenCode Go API key".to_owned(),
            label_placeholder: "Optional label".to_owned(),
        },
    }
}

impl DynaModelPoolPlugin {
    pub(crate) async fn dispatch_account_source(
        &self,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        match method {
            contracts::REGISTER_ACCOUNT_SOURCE => self.handle_register_account_source(input),
            contracts::UNREGISTER_ACCOUNT_SOURCE => self.handle_unregister_account_source(input),
            contracts::LIST_ACCOUNT_PROVIDERS => self.handle_list_account_providers().await,
            contracts::ACCOUNTS_SNAPSHOT => self.handle_accounts_snapshot(),
            contracts::SIGNIN_START => self.handle_source_signin_start(input).await,
            contracts::SIGNIN_FINISH => self.handle_source_signin_finish(input).await,
            contracts::SIGNIN_CANCEL => self.handle_source_signin_cancel(input),
            contracts::ACCOUNT_REMOVE => self.handle_delete_account(input).await,
            contracts::ACCOUNT_SET_PREFERRED => self.handle_account_set_preferred(input).await,
            contracts::LIST_MODELS => self.handle_list_models(input).await,
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unsupported method {SERVICE_NAME}.{other}"),
            )),
        }
    }

    pub(crate) fn handle_register_account_source(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::RegisterAccountSourceReq = input.parse_json()?;
        let service = req.service.trim();
        if service.is_empty() || service == SERVICE_NAME {
            return Err(KernelError::plugin(
                "invalid_source",
                format!("invalid account source '{service}'"),
            ));
        }
        let mut guard = self
            .account_sources
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "account sources lock poisoned"))?;
        if !guard.iter().any(|existing| existing == service) {
            guard.push(service.to_owned());
        }
        Ok(Payload::empty())
    }

    pub(crate) fn handle_unregister_account_source(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::UnregisterAccountSourceReq = input.parse_json()?;
        let service = req.service.trim();
        let mut guard = self
            .account_sources
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "account sources lock poisoned"))?;
        guard.retain(|existing| existing != service);
        Ok(Payload::empty())
    }

    pub(crate) async fn handle_list_account_providers(&self) -> Result<Payload, KernelError> {
        let mut providers = pool_providers();
        for snapshot in self.external_snapshots().await {
            providers.extend(snapshot.providers);
        }
        Payload::json(&contracts::ListAccountProvidersRes { providers })
    }

    pub(crate) fn handle_accounts_snapshot(&self) -> Result<Payload, KernelError> {
        Payload::json(&self.own_accounts_snapshot()?)
    }

    pub(crate) fn own_accounts_snapshot(&self) -> Result<contracts::AccountsSnapshot, KernelError> {
        let now = now_unix_secs();
        let accounts = self
            .store
            .list_accounts(None)
            .map_err(store_to_kernel_err)?;
        let mut items = Vec::with_capacity(accounts.len());
        for account in &accounts {
            items.push(self.account_item(account, now)?);
        }
        Ok(contracts::AccountsSnapshot {
            providers: pool_providers(),
            accounts: items,
            pending_signin: self.pending_source_signin(),
            error: None,
        })
    }

    pub(crate) async fn handle_source_signin_start(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::SignInStartReq = input.parse_json()?;
        let vendor = provider_id_to_vendor(&req.provider_id)?;
        self.cancel_active_signin();
        if vendor == Vendor::OpenCodeGo {
            let pending = PendingKeySignIn {
                attempt_id: generate_opaque_id("key"),
                reconnect_account_id: req.reconnect_account_id,
            };
            let res = key_pending_signin(&pending);
            *self
                .pending_key_signin
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(pending);
            return Payload::json(&res);
        }
        let existing = self
            .store
            .list_accounts(Some(vendor))
            .map_err(store_to_kernel_err)?
            .len();
        let label = format!("{} {}", vendor_name(vendor), existing + 1);
        let body = Payload::json(&json!({
            "vendor": vendor.as_str(),
            "label": label,
            "reconnect_account_id": req.reconnect_account_id,
        }))?;
        let started: StartSignInRes = self.handle_oauth_start(body).await?.parse_json()?;
        self.set_oauth_signin(Some(OAuthPendingSignIn {
            attempt_id: started.attempt_id.clone(),
            vendor,
            auth_url: started.auth_url.clone(),
            reconnect_account_id: req.reconnect_account_id.clone(),
        }));
        Payload::json(&oauth_pending_signin(
            started.attempt_id,
            vendor,
            started.auth_url,
            req.reconnect_account_id,
        ))
    }

    pub(crate) async fn handle_source_signin_finish(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::SignInFinishReq = input.parse_json()?;
        if self.has_pending_key_attempt(&req.attempt_id) {
            let res = self
                .add_key(Vendor::OpenCodeGo, &req.input, req.label.as_deref())
                .await?;
            self.clear_pending_key_attempt(&req.attempt_id);
            return Payload::json(&contracts::SignInFinishRes {
                account_id: res.account_id,
            });
        }
        let vendor = self.oauth.attempt_vendor(&req.attempt_id).ok();
        let body = Payload::json(&json!({
            "attempt_id": req.attempt_id,
            "input": req.input.trim(),
        }))?;
        let res: SignInStatusRes = self
            .handle_oauth_callback(body)
            .await
            .map_err(|error| finish_error(vendor, error))?
            .parse_json()?;
        self.clear_matching_oauth_signin(&req.attempt_id);
        let account_id = res.account_id.ok_or_else(|| {
            KernelError::plugin("oauth_error", "sign-in completed without an account id")
        })?;
        Payload::json(&contracts::SignInFinishRes { account_id })
    }

    pub(crate) fn handle_source_signin_cancel(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::SignInCancelReq = input.parse_json()?;
        if self.clear_pending_key_attempt(&req.attempt_id) {
            return Ok(Payload::empty());
        }
        let _ = self
            .oauth
            .cancel_sign_in(&req.attempt_id)
            .map_err(oauth_to_kernel_err)?;
        self.clear_matching_oauth_signin(&req.attempt_id);
        Ok(Payload::empty())
    }

    pub(crate) async fn handle_account_set_preferred(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let req: contracts::AccountSetPreferredReq = input.parse_json()?;
        let account = self
            .store
            .get_account(&req.account_id)
            .map_err(store_to_kernel_err)?
            .ok_or_else(|| store_to_kernel_err(StoreError::NotFound(req.account_id.clone())))?;
        if req.preferred {
            self.store
                .set_preference(account.vendor, &req.account_id)
                .await
                .map_err(store_to_kernel_err)?;
        } else if self
            .store
            .get_preference(account.vendor)
            .map_err(store_to_kernel_err)?
            .as_deref()
            == Some(req.account_id.as_str())
        {
            self.store
                .clear_preference(account.vendor)
                .await
                .map_err(store_to_kernel_err)?;
        }
        Ok(Payload::empty())
    }

    pub(crate) async fn handle_list_models(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: contracts::ListModelsReq = input.parse_json()?;
        let vendor = provider_id_to_vendor(&req.provider_id)?;
        let models = if vendor == Vendor::OpenCodeGo {
            self.opencode_go_models().await
        } else {
            Vec::new()
        };
        Payload::json(&contracts::ListModelsRes { models })
    }

    pub(crate) fn registered_sources(&self) -> Result<Vec<String>, KernelError> {
        let guard = self
            .account_sources
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "account sources lock poisoned"))?;
        Ok(guard.clone())
    }

    fn account_item(
        &self,
        account: &AccountRecord,
        now: i64,
    ) -> Result<contracts::AccountItem, KernelError> {
        let preferred_id = self
            .store
            .get_preference(account.vendor)
            .map_err(store_to_kernel_err)?;
        let reading = self.quota.get_reading(&account.id, now).ok().flatten();
        Ok(contracts::AccountItem {
            id: account.id.clone(),
            provider_id: provider_id(account.vendor).to_owned(),
            label: account.label.clone(),
            identity: account.identity.clone(),
            state: map_state(account.state),
            state_detail: state_detail(account.vendor, account.state),
            preferred: Some(preferred_id.as_deref() == Some(account.id.as_str())),
            serves: None,
            actions: account_actions(account.state),
            usage: Some(reading_windows(reading.as_ref(), now)),
        })
    }

    fn pending_source_signin(&self) -> Option<contracts::PendingSignIn> {
        let key_pending = self
            .pending_key_signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(pending) = key_pending {
            return Some(key_pending_signin(&pending));
        }
        self.oauth_signin().map(|pending| {
            oauth_pending_signin(
                pending.attempt_id,
                pending.vendor,
                pending.auth_url,
                pending.reconnect_account_id,
            )
        })
    }

    fn cancel_active_signin(&self) {
        *self
            .pending_key_signin
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(pending) = self.oauth_signin() {
            let _ = self.oauth.cancel_sign_in(&pending.attempt_id);
        }
        self.set_oauth_signin(None);
    }

    fn has_pending_key_attempt(&self, attempt_id: &str) -> bool {
        self.pending_key_signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|pending| pending.attempt_id == attempt_id)
    }

    fn clear_pending_key_attempt(&self, attempt_id: &str) -> bool {
        let mut guard = self
            .pending_key_signin
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|pending| pending.attempt_id == attempt_id)
        {
            *guard = None;
            return true;
        }
        false
    }

    fn clear_matching_oauth_signin(&self, attempt_id: &str) {
        let matches = self
            .oauth_signin()
            .is_some_and(|pending| pending.attempt_id == attempt_id);
        if matches {
            self.set_oauth_signin(None);
        }
    }

    async fn opencode_go_models(&self) -> Vec<contracts::ModelOption> {
        let Some(ctx) = self.ctx.get() else {
            return Vec::new();
        };
        let Ok(out) = ctx
            .call_service(OPENCODE_GO_SERVICE, "list_models", Payload::empty())
            .await
        else {
            return Vec::new();
        };
        let Ok(res) = out.parse_json::<ProviderModelsRes>() else {
            return Vec::new();
        };
        res.models
            .into_iter()
            .map(|id| contracts::ModelOption { id, label: None })
            .collect()
    }
}
