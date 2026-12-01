use std::collections::HashMap;

use dyna_accounts_contracts::{
    self as contracts, ACCOUNTS_SERVICE, AccountIdReq, AccountProvider, AccountState, AuthKind,
    LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes, ListModelsReq, ListModelsRes, ModelOption,
    PendingSignIn, ProviderCapability, REGISTER_PROVIDER, RefreshUsageReq, RefreshUsageRes,
    RegisterProviderReq, SignInCancelReq, SignInFinishReq, SignInFinishRes, SignInPendingRes,
    SignInStartReq, SignInStep, UNREGISTER_PLUGIN, UnregisterPluginReq,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::json;

use crate::oauth::{SignInStatusRes, StartSignInRes, generate_opaque_id};
use crate::refresh::RefreshMode;
use crate::signin::{PendingSignIn as OAuthPendingSignIn, vendor_icon, vendor_name};
use crate::store::{AccountRecord, Vendor};
use crate::vendor::models::derive_model_label;
use crate::vendor::opencode_go::OPENCODE_GO_SERVICE;
use crate::{
    DynaModelPoolPlugin, PLUGIN_ID, SERVICE_NAME, now_unix_secs, oauth_to_kernel_err,
    store_to_kernel_err,
};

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

pub(crate) async fn register_providers(ctx: &Context) {
    for vendor in [Vendor::Claude, Vendor::Codex, Vendor::OpenCodeGo] {
        let req = RegisterProviderReq {
            plugin_id: PLUGIN_ID.to_owned(),
            provider: pool_provider(vendor),
        };
        if let Ok(payload) = Payload::json(&req) {
            let _ = ctx
                .call_service(ACCOUNTS_SERVICE, REGISTER_PROVIDER, payload)
                .await;
        }
    }
}

pub(crate) async fn unregister_providers(ctx: &Context) {
    let req = UnregisterPluginReq {
        plugin_id: PLUGIN_ID.to_owned(),
    };
    if let Ok(payload) = Payload::json(&req) {
        let _ = ctx
            .call_service(ACCOUNTS_SERVICE, UNREGISTER_PLUGIN, payload)
            .await;
    }
}

fn pool_provider(vendor: Vendor) -> AccountProvider {
    AccountProvider {
        id: vendor.provider_id().to_owned(),
        name: vendor_name(vendor).to_owned(),
        icon: vendor_icon(vendor).to_owned(),
        service: SERVICE_NAME.to_owned(),
        runtime_id: None,
        auth_kind: if vendor == Vendor::OpenCodeGo {
            AuthKind::ApiKey
        } else {
            AuthKind::SignIn
        },
        capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
    }
}

fn provider_id_to_vendor(id: &str) -> Result<Vendor, KernelError> {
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

fn oauth_pending_signin(
    attempt_id: String,
    vendor: Vendor,
    auth_url: String,
    reconnect_account_id: Option<String>,
) -> PendingSignIn {
    PendingSignIn {
        attempt_id,
        provider_id: vendor.provider_id().to_owned(),
        reconnect_account_id,
        step: SignInStep::OAuthLink {
            auth_url,
            instructions: format!(
                "Copy the sign-in link and open it in your browser. After you sign in to {}, paste the address you land on, or the code it shows, below.",
                vendor_name(vendor)
            ),
            placeholder: "Paste the address or code".to_owned(),
        },
    }
}

fn key_pending_signin(pending: &PendingKeySignIn) -> PendingSignIn {
    PendingSignIn {
        attempt_id: pending.attempt_id.clone(),
        provider_id: Vendor::OpenCodeGo.provider_id().to_owned(),
        reconnect_account_id: pending.reconnect_account_id.clone(),
        step: SignInStep::ApiKey {
            instructions:
                "Paste an OpenCode Go API key. It is checked against OpenCode Go before saving."
                    .to_owned(),
            placeholder: "Paste OpenCode Go API key".to_owned(),
            label_placeholder: "Optional label".to_owned(),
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

impl DynaModelPoolPlugin {
    pub(crate) async fn dispatch_vendor_callback(
        &self,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        match method {
            contracts::SIGNIN_START => self.handle_signin_start(input).await,
            contracts::SIGNIN_FINISH => self.handle_signin_finish(input).await,
            contracts::SIGNIN_CANCEL => self.handle_signin_cancel(input),
            contracts::SIGNIN_PENDING => self.handle_signin_pending(),
            contracts::ACCOUNT_DELETE_CREDENTIALS => self.handle_delete_credentials(input).await,
            contracts::REFRESH_USAGE => self.handle_refresh_usage(input).await,
            contracts::LIST_MODELS => self.handle_list_models(input).await,
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unsupported method {SERVICE_NAME}.{other}"),
            )),
        }
    }

    async fn handle_signin_start(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SignInStartReq = input.parse_json()?;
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
        let existing = self.count_provider_accounts(vendor.provider_id()).await;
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

    async fn handle_signin_finish(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SignInFinishReq = input.parse_json()?;
        if self.has_pending_key_attempt(&req.attempt_id) {
            let res = self
                .add_key(Vendor::OpenCodeGo, &req.input, req.label.as_deref())
                .await?;
            self.clear_pending_key_attempt(&req.attempt_id);
            return Payload::json(&SignInFinishRes {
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
        Payload::json(&SignInFinishRes { account_id })
    }

    fn handle_signin_cancel(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SignInCancelReq = input.parse_json()?;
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

    fn handle_signin_pending(&self) -> Result<Payload, KernelError> {
        let key_pending = self
            .pending_key_signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let pending = if let Some(pending) = key_pending {
            Some(key_pending_signin(&pending))
        } else {
            self.oauth_signin().map(|pending| {
                oauth_pending_signin(
                    pending.attempt_id,
                    pending.vendor,
                    pending.auth_url,
                    pending.reconnect_account_id,
                )
            })
        };
        Payload::json(&SignInPendingRes { pending })
    }

    async fn handle_delete_credentials(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        self.store
            .delete_credentials(&req.account_id)
            .await
            .map_err(store_to_kernel_err)?;
        let _ = self.refresh.evict_account(&req.account_id);
        self.usage.forget(&req.account_id);
        Ok(Payload::empty())
    }

    async fn handle_refresh_usage(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RefreshUsageReq = input.parse_json()?;
        let vendor_map = self.account_vendor_map().await;
        let mut by_vendor: HashMap<Vendor, Vec<String>> = HashMap::new();
        for id in req.account_ids {
            if let Some(&vendor) = vendor_map.get(&id) {
                by_vendor.entry(vendor).or_default().push(id);
            }
        }
        let mut res = RefreshUsageRes::default();
        for (vendor, ids) in by_vendor {
            if let Ok(adapter) = self.adapter_for(vendor) {
                let (readings, errors) = self.usage.refresh_accounts(adapter.as_ref(), &ids).await;
                res.readings.extend(readings);
                res.errors.extend(errors);
            }
        }
        Payload::json(&res)
    }

    async fn handle_list_models(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ListModelsReq = input.parse_json()?;
        let vendor = provider_id_to_vendor(&req.provider_id)?;
        let models = match vendor {
            Vendor::OpenCodeGo => self.opencode_go_models().await,
            Vendor::Claude | Vendor::Codex => self.vendor_models(vendor).await?,
        };
        Payload::json(&ListModelsRes { models })
    }

    async fn vendor_models(&self, vendor: Vendor) -> Result<Vec<ModelOption>, KernelError> {
        let adapter = self.adapter_for(vendor)?;
        let Some(account) = self.active_account_for(vendor).await else {
            return Ok(adapter.static_models());
        };
        let now = now_unix_secs();
        let active =
            if account.grant.expires_at <= now.saturating_add(self.refresh.fresh_margin_secs()) {
                self.refresh
                    .refresh_account(&account.id, adapter.as_ref(), RefreshMode::OnDemand, now)
                    .await
                    .unwrap_or(account)
            } else {
                account
            };
        match adapter.list_models(&active).await {
            Ok(models) if !models.is_empty() => Ok(models),
            _ => Ok(adapter.static_models()),
        }
    }

    async fn active_account_for(&self, vendor: Vendor) -> Option<AccountRecord> {
        let ctx = self.ctx.get()?;
        let req = ListAccountsReq {
            provider_id: Some(vendor.provider_id().to_owned()),
        };
        let payload = Payload::json(&req).ok()?;
        let out = ctx
            .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
            .ok()?;
        let res: ListAccountsRes = out.parse_json().ok()?;
        for account in res.accounts {
            if account.state != AccountState::Active {
                continue;
            }
            if let Ok(Some(record)) = self.store.get_account(&account.id) {
                return Some(record);
            }
        }
        None
    }

    async fn count_provider_accounts(&self, provider_id: &str) -> usize {
        let Some(ctx) = self.ctx.get() else {
            return 0;
        };
        let req = ListAccountsReq {
            provider_id: Some(provider_id.to_owned()),
        };
        let Ok(payload) = Payload::json(&req) else {
            return 0;
        };
        ctx.call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
            .ok()
            .and_then(|out| out.parse_json::<ListAccountsRes>().ok())
            .map_or(0, |res| res.accounts.len())
    }

    async fn account_vendor_map(&self) -> HashMap<String, Vendor> {
        let Some(ctx) = self.ctx.get() else {
            return HashMap::new();
        };
        let Ok(payload) = Payload::json(&ListAccountsReq::default()) else {
            return HashMap::new();
        };
        let Ok(out) = ctx
            .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, payload)
            .await
        else {
            return HashMap::new();
        };
        let Ok(res) = out.parse_json::<ListAccountsRes>() else {
            return HashMap::new();
        };
        res.accounts
            .into_iter()
            .filter_map(|a| Vendor::parse(&a.provider_id).ok().map(|v| (a.id, v)))
            .collect()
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

    async fn opencode_go_models(&self) -> Vec<ModelOption> {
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
            .map(|id| {
                let label = derive_model_label(&id);
                ModelOption { id, label }
            })
            .collect()
    }
}
