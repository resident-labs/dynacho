mod accounts;
mod api_keys;
mod home_card;
mod signin;
pub mod http_client;
pub mod oauth;
pub mod quota;
mod quota_status;
pub mod refresh;
pub mod store;
pub mod stream_draft;
pub mod vendor;

#[cfg(test)]
mod accounts_tests;
#[cfg(test)]
mod api_keys_tests;
#[cfg(test)]
mod oauth_tests;
#[cfg(test)]
mod quota_status_tests;
#[cfg(test)]
pub(crate) mod stream_draft_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod signin_tests;

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::{Deserialize, Serialize};

use crate::oauth::{OAuthError, OAuthManager, StartSignInReq, SubmitCallbackReq};

use crate::quota_status::UsageFetcher;
use crate::quota::{
    AdmissionConfig, QuotaError, QuotaRouter, RouteRequest, RoutingAccountView, now_unix_secs,
};
use crate::refresh::{
    DEFAULT_SHUTDOWN_DRAIN_TIMEOUT, RefreshConfig, RefreshManager, RefreshMode,
};
use crate::store::{
    AccountRecord, AccountState, AccountSummary, PoolStore, QuarantineRequest, StoreError, Vendor,
};
use crate::stream_draft::StreamContext;
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError, VendorRegistry};

pub const PLUGIN_ID: &str = "dyna.model-pool";
pub const PLUGIN_VERSION: &str = "0.1.0";
pub const SERVICE_NAME: &str = "service.dyna_model_pool";

#[derive(Debug, Deserialize)]
struct ListAccountsReq {
    #[serde(default)]
    vendor: Option<Vendor>,
}

#[derive(Debug, Deserialize)]
struct AccountIdReq {
    account_id: String,
}

#[derive(Debug, Deserialize)]
struct VendorReq {
    vendor: Vendor,
}

#[derive(Debug, Deserialize)]
struct SetPreferenceReq {
    vendor: Vendor,
    account_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PreferenceRes {
    vendor: Vendor,
    preferred_account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SetSoftPinReq {
    session_id: String,
    vendor: Vendor,
    account_id: String,
}

#[derive(Debug, Deserialize)]
struct ClearSoftPinReq {
    session_id: String,
    vendor: Vendor,
}

#[derive(Debug, Deserialize)]
struct RoutingSnapshotReq {
    vendor: Vendor,
    #[serde(default)]
    model: String,
}

#[derive(Debug, Deserialize)]
struct AttemptIdReq {
    attempt_id: String,
}

pub struct DynaModelPoolPlugin {
    store: Arc<PoolStore>,
    refresh: Arc<RefreshManager>,
    quota: Arc<QuotaRouter>,
    oauth: Arc<OAuthManager>,
    vendors: RwLock<VendorRegistry>,
    usage: UsageFetcher,
    stream_ctx: StreamContext,
    signin: Mutex<signin::SignInView>,
    api_keys: Mutex<api_keys::ApiKeysView>,
}

impl DynaModelPoolPlugin {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let store = Arc::new(PoolStore::open(path)?);
        Ok(Self::from_store(store))
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        let store = Arc::new(PoolStore::in_memory()?);
        Ok(Self::from_store(store))
    }

    fn from_store(store: Arc<PoolStore>) -> Self {
        let refresh = Arc::new(RefreshManager::new(
            Arc::clone(&store),
            RefreshConfig::default(),
        ));
        let quota = Arc::new(QuotaRouter::new(
            Arc::clone(&store),
            AdmissionConfig::default(),
        ));
        Self::with_parts(store, refresh, quota, VendorRegistry::with_placeholders())
    }

    pub fn with_parts(
        store: Arc<PoolStore>,
        refresh: Arc<RefreshManager>,
        quota: Arc<QuotaRouter>,
        vendors: VendorRegistry,
    ) -> Self {
        let oauth = Arc::new(OAuthManager::new(Arc::clone(&store)));
        let stream_ctx = StreamContext::new();
        let usage = UsageFetcher::new(Arc::clone(&quota), Arc::clone(&refresh), stream_ctx.clone());
        Self {
            store,
            refresh,
            quota,
            oauth,
            usage,
            stream_ctx,
            vendors: RwLock::new(vendors),
            signin: Mutex::new(signin::SignInView::default()),
            api_keys: Mutex::new(api_keys::ApiKeysView::default()),
        }
    }

    pub fn stream_context(&self) -> &StreamContext {
        &self.stream_ctx
    }

    pub fn store(&self) -> &Arc<PoolStore> {
        &self.store
    }

    pub fn refresh(&self) -> &Arc<RefreshManager> {
        &self.refresh
    }

    pub fn quota(&self) -> &Arc<QuotaRouter> {
        &self.quota
    }

    pub fn oauth(&self) -> &Arc<OAuthManager> {
        &self.oauth
    }

    pub fn register_vendor(&self, adapter: Arc<dyn VendorAdapter>) -> Result<(), KernelError> {
        let mut guard = self
            .vendors
            .write()
            .map_err(|_| KernelError::plugin("lock_poisoned", "vendor registry lock poisoned"))?;
        guard.register(adapter);
        Ok(())
    }

    async fn dispatch(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        if service != SERVICE_NAME {
            return Err(KernelError::ServiceNotFound(service.to_owned()));
        }
        match method {
            "complete" => self.handle_complete(input).await,
            "oauth_start" => self.handle_oauth_start(input).await,
            "oauth_callback" => self.handle_oauth_callback(input).await,
            "oauth_status" => self.handle_oauth_status(input),
            "oauth_cancel" => self.handle_oauth_cancel(input),
            "list_accounts" => self.handle_list_accounts(input),
            "activate_account" => self.handle_activate_account(input),
            "delete_account" => self.handle_delete_account(input),
            "get_preference" => self.handle_get_preference(input),
            "set_preference" => self.handle_set_preference(input),
            "clear_preference" => self.handle_clear_preference(input),
            "set_soft_pin" => self.handle_set_soft_pin(input),
            "clear_soft_pin" => self.handle_clear_soft_pin(input),
            "routing_snapshot" => self.handle_routing_snapshot(input),
            "quota_status" => self.handle_quota_status(input).await,
            "render_ui" => self.handle_render_ui(input).await,
            "ui_action" => self.handle_ui_action(input).await,
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unsupported method {SERVICE_NAME}.{other}"),
            )),
        }
    }

    async fn handle_complete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: CompleteReq = input.parse_json()?;
        let vendor = resolve_vendor(&req)?;
        let adapter = self.adapter_for(vendor)?;
        let res = self.execute_complete(vendor, &adapter, req).await?;
        Payload::json(&res)
    }

    async fn execute_complete(
        &self,
        vendor: Vendor,
        adapter: &Arc<dyn VendorAdapter>,
        req: CompleteReq,
    ) -> Result<CompleteRes, KernelError> {
        let route = RouteRequest {
            vendor,
            model: req.config.model.clone(),
            session_id: req.stream_session_id.clone(),
        };
        let mut tried = HashSet::new();
        let mut last_err: Option<VendorError> = None;
        loop {
            let selection = match self.quota.select_with_admission(&route, &tried).await {
                Ok(sel) => sel,
                Err(quota_err) => {
                    return match last_err {
                        Some(err) => Err(vendor_to_kernel_err(err)),
                        None => Err(quota_to_kernel_err(quota_err)),
                    };
                }
            };
            let account = selection.account;
            match self
                .complete_with_refresh(adapter.as_ref(), &account, req.clone())
                .await
            {
                Ok(res) => {
                    self.record_success(adapter, &account, req.stream_session_id.as_deref());
                    return Ok(res);
                }
                Err(err) => {
                    let retryable =
                        self.handle_complete_error(adapter.as_ref(), &account, &route.model, &err)?;
                    if !retryable {
                        return Err(vendor_to_kernel_err(err));
                    }
                    last_err = Some(err);
                    tried.insert(account.id);
                }
            }
        }
    }

    fn record_success(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        session_id: Option<&str>,
    ) {
        if let Some(session_id) = session_id {
            let _ = self.quota.bind_session_affinity(
                session_id,
                account.vendor,
                &account.id,
                now_unix_secs(),
            );
        }
        self.usage
            .refresh_if_stale(Arc::clone(adapter), account.clone());
    }

    async fn complete_with_refresh(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
        req: CompleteReq,
    ) -> Result<CompleteRes, VendorError> {
        let now = now_unix_secs();
        let active = if account.grant.expires_at
            <= now.saturating_add(self.refresh.fresh_margin_secs())
        {
            self.refresh
                .refresh_account(&account.id, adapter, RefreshMode::OnDemand, now)
                .await
                .unwrap_or_else(|_| account.clone())
        } else {
            account.clone()
        };
        match adapter.complete(&active, req.clone()).await {
            Ok(res) => Ok(res),
            Err(err)
                if matches!(
                    adapter.classify_error(&err),
                    ErrorClassification::Unauthorized
                ) =>
            {
                let mode = RefreshMode::ForceIfUnchanged {
                    expected_updated_at: active.updated_at,
                };
                let refreshed = self
                    .refresh
                    .refresh_account(&active.id, adapter, mode, now_unix_secs())
                    .await
                    .map_err(|_| err)?;
                adapter.complete(&refreshed, req).await
            }
            Err(err) => Err(err),
        }
    }

    fn handle_complete_error(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
        model: &str,
        err: &VendorError,
    ) -> Result<bool, KernelError> {
        let now = now_unix_secs();
        match adapter.classify_error(err) {
            ErrorClassification::QuotaRefusal {
                retry_after,
                model_scoped,
            } => {
                if !model_scoped {
                    self.quota
                        .record_quota_refusal(&account.id, account.registration_epoch, now)
                        .map_err(quota_to_kernel_err)?;
                }
                if let Some(dur) = retry_after {
                    let scope = if model_scoped { Some(model) } else { None };
                    self.quota
                        .record_cooldown(&account.id, scope, dur, "quota_refusal")
                        .map_err(quota_to_kernel_err)?;
                }
                Ok(true)
            }
            ErrorClassification::Cooldown {
                duration,
                model_scoped,
            } => {
                let scope = if model_scoped { Some(model) } else { None };
                self.quota
                    .record_cooldown(&account.id, scope, duration, "upstream_cooldown")
                    .map_err(quota_to_kernel_err)?;
                Ok(true)
            }
            ErrorClassification::Quarantine { permanent, reason } => {
                let state = if permanent {
                    AccountState::SignInExpired
                } else {
                    AccountState::Quarantined
                };
                let _ = self.store.quarantine_account(QuarantineRequest {
                    id: account.id.clone(),
                    expected_epoch: account.registration_epoch,
                    state,
                    reason,
                    now,
                });
                Ok(true)
            }
            ErrorClassification::Unauthorized | ErrorClassification::Transient => Ok(true),
            ErrorClassification::Fatal => Ok(false),
        }
    }

    fn adapter_for(&self, vendor: Vendor) -> Result<Arc<dyn VendorAdapter>, KernelError> {
        let guard = self
            .vendors
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "vendor registry lock poisoned"))?;
        guard.get(vendor).ok_or_else(|| {
            KernelError::plugin("unknown_vendor", format!("no adapter for vendor '{vendor:?}'"))
        })
    }

    fn handle_list_accounts(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ListAccountsReq = if input.body.is_empty() {
            ListAccountsReq { vendor: None }
        } else {
            input.parse_json()?
        };
        let summaries: Vec<AccountSummary> = self
            .store
            .list_summaries(req.vendor)
            .map_err(store_to_kernel_err)?;
        Payload::json(&summaries)
    }

    fn handle_activate_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        let updated = self
            .store
            .activate_account(&req.account_id, now_unix_secs())
            .map_err(store_to_kernel_err)?;
        Payload::json(&updated.summary())
    }

    fn handle_delete_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        self.store
            .delete_account(&req.account_id)
            .map_err(store_to_kernel_err)?;
        let _ = self.quota.evict_account(&req.account_id);
        let _ = self.refresh.evict_account(&req.account_id);
        self.usage.forget(&req.account_id);
        Ok(Payload::empty())
    }

    fn handle_get_preference(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: VendorReq = input.parse_json()?;
        let preferred_account_id = self
            .store
            .get_preference(req.vendor)
            .map_err(store_to_kernel_err)?;
        Payload::json(&PreferenceRes {
            vendor: req.vendor,
            preferred_account_id,
        })
    }

    fn handle_set_preference(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SetPreferenceReq = input.parse_json()?;
        self.store
            .set_preference(req.vendor, &req.account_id, now_unix_secs())
            .map_err(store_to_kernel_err)?;
        Payload::json(&PreferenceRes {
            vendor: req.vendor,
            preferred_account_id: Some(req.account_id),
        })
    }

    fn handle_clear_preference(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: VendorReq = input.parse_json()?;
        self.store
            .clear_preference(req.vendor)
            .map_err(store_to_kernel_err)?;
        Payload::json(&PreferenceRes {
            vendor: req.vendor,
            preferred_account_id: None,
        })
    }

    fn handle_set_soft_pin(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SetSoftPinReq = input.parse_json()?;
        self.quota
            .set_soft_pin(req.session_id, req.vendor, req.account_id)
            .map_err(quota_to_kernel_err)?;
        Ok(Payload::empty())
    }

    fn handle_clear_soft_pin(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: ClearSoftPinReq = input.parse_json()?;
        self.quota
            .clear_soft_pin(&req.session_id, req.vendor)
            .map_err(quota_to_kernel_err)?;
        Ok(Payload::empty())
    }

    async fn handle_oauth_start(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: StartSignInReq = input.parse_json()?;
        let adapter = self.adapter_for(req.vendor)?;
        let res = self
            .oauth
            .start_sign_in(req, adapter.as_ref(), now_unix_secs())
            .await
            .map_err(oauth_to_kernel_err)?;
        Payload::json(&res)
    }

    async fn handle_oauth_callback(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SubmitCallbackReq = input.parse_json()?;
        let vendor = self
            .oauth
            .attempt_vendor(&req.attempt_id)
            .map_err(oauth_to_kernel_err)?;
        let adapter = self.adapter_for(vendor)?;
        let res = self
            .oauth
            .submit_callback(req, adapter.as_ref(), now_unix_secs())
            .await
            .map_err(oauth_to_kernel_err)?;
        if let Some(account_id) = res.account_id.as_deref() {
            let _ = self.quota.clear_cooldowns(account_id);
            let _ = self.refresh.reset_backoff(account_id);
        }
        Payload::json(&res)
    }

    fn handle_oauth_status(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AttemptIdReq = input.parse_json()?;
        let res = self
            .oauth
            .poll_status(&req.attempt_id, now_unix_secs())
            .map_err(oauth_to_kernel_err)?;
        Payload::json(&res)
    }

    fn handle_oauth_cancel(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AttemptIdReq = input.parse_json()?;
        let _ = self
            .oauth
            .cancel_sign_in(&req.attempt_id)
            .map_err(oauth_to_kernel_err)?;
        Ok(Payload::empty())
    }

    fn handle_routing_snapshot(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: RoutingSnapshotReq = input.parse_json()?;
        let views: Vec<RoutingAccountView> = self
            .quota
            .routing_snapshot(req.vendor, &req.model, now_unix_secs())
            .map_err(quota_to_kernel_err)?;
        Payload::json(&views)
    }
}

impl PluginInstance for DynaModelPoolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: PLUGIN_VERSION.to_owned(),
            provides: vec![SERVICE_NAME.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE_NAME)?;
            home_card::register(&ctx).await;
            accounts::register(&ctx).await;
            self.stream_ctx.set(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self.stream_ctx.take();
            if let Some(ctx) = ctx {
                home_card::unregister(&ctx).await;
            }
            let _ = self
                .refresh
                .begin_shutdown_drain(DEFAULT_SHUTDOWN_DRAIN_TIMEOUT)
                .await;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { self.dispatch(service, method, input).await })
    }
}

fn resolve_vendor(req: &CompleteReq) -> Result<Vendor, KernelError> {
    let provider = req.config.provider.to_ascii_lowercase();
    if provider.contains("claude") || provider.contains("anthropic") {
        return Ok(Vendor::Claude);
    }
    if provider.contains("codex") || provider.contains("openai") {
        return Ok(Vendor::Codex);
    }
    let model = req.config.model.to_ascii_lowercase();
    if model.contains("claude") {
        return Ok(Vendor::Claude);
    }
    if model.contains("codex") || model.starts_with("gpt-") || model.starts_with("o3") || model.starts_with("o4") {
        return Ok(Vendor::Codex);
    }
    Err(KernelError::plugin(
        "unknown_vendor",
        format!(
            "cannot resolve vendor for provider '{}' model '{}'",
            req.config.provider, req.config.model
        ),
    ))
}

fn store_to_kernel_err(err: StoreError) -> KernelError {
    let code = match &err {
        StoreError::NotFound(_) => "not_found",
        StoreError::InvalidState { .. } => "invalid_state",
        StoreError::EpochMismatch { .. } => "epoch_mismatch",
        StoreError::IdentityMismatch { .. } => "identity_mismatch",
        StoreError::VendorMismatch { .. } => "vendor_mismatch",
        StoreError::InvalidVendor(_) => "invalid_vendor",
        StoreError::Io(_) | StoreError::Sqlite(_) | StoreError::LockPoisoned => "store_error",
    };
    KernelError::plugin(code, err.to_string())
}

fn quota_to_kernel_err(err: QuotaError) -> KernelError {
    let code = match &err {
        QuotaError::NoAccounts(_) => "no_accounts",
        QuotaError::Cooldown { .. } => "cooldown",
        QuotaError::AllSpent { .. } => "quota_spent",
        QuotaError::Store(_) => "store_error",
        QuotaError::LockPoisoned => "lock_poisoned",
    };
    KernelError::plugin(code, err.to_string())
}

fn oauth_to_kernel_err(err: OAuthError) -> KernelError {
    let code = match &err {
        OAuthError::InvalidLabel | OAuthError::MissingCode | OAuthError::StateMismatch => "invalid",
        OAuthError::AttemptNotFound(_) => "not_found",
        OAuthError::AttemptExpired => "expired",
        OAuthError::WrongAccount => "wrong_account",
        OAuthError::AttemptInactive
        | OAuthError::ReconnectUnavailable(_)
        | OAuthError::TooManyAttempts => "conflict",
        OAuthError::Store(_) => "store_error",
        OAuthError::Vendor(_) => "oauth_error",
        OAuthError::LockPoisoned => "lock_poisoned",
    };
    KernelError::plugin(code, err.to_string())
}

fn vendor_error_code(err: &VendorError) -> &'static str {
    match err {
        VendorError::HttpStatus { .. } => "upstream_http",
        VendorError::InvalidGrant { .. } => "invalid_grant",
        VendorError::Network(_) => "network_error",
        VendorError::NotImplemented(_) => "not_implemented",
        VendorError::Other(_) => "vendor_error",
    }
}

fn vendor_to_kernel_err(err: VendorError) -> KernelError {
    KernelError::plugin(vendor_error_code(&err), err.to_string())
}
