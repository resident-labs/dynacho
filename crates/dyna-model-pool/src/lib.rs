mod account_sources;
pub mod account_switch;
mod accounts;
mod add_key;
mod api_keys;
pub mod context_cell;
mod home_card;
pub mod http_client;
pub mod oauth;
pub mod quota;
mod quota_continuing;
#[cfg(test)]
mod quota_refusal_tests;
mod quota_status;
pub mod refresh;
mod signin;
pub mod store;
pub mod stream_draft;
mod usage_fetch;
pub mod vendor;

#[cfg(test)]
mod account_sources_tests;
#[cfg(test)]
mod account_switch_tests;
#[cfg(test)]
mod accounts_tests;
#[cfg(test)]
mod add_key_tests;
#[cfg(test)]
mod api_keys_tests;
#[cfg(test)]
mod oauth_tests;
#[cfg(test)]
mod plugin_tests;
#[cfg(test)]
mod quota_status_tests;
#[cfg(test)]
mod signin_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod stream_draft_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::{Deserialize, Serialize};

use crate::oauth::{OAuthError, OAuthManager, StartSignInReq, SubmitCallbackReq};

use crate::context_cell::ContextCell;
use crate::quota::{
    AdmissionConfig, QuotaError, QuotaRouter, RouteRequest, RoutingAccountView, now_unix_secs,
};
use crate::refresh::{DEFAULT_SHUTDOWN_DRAIN_TIMEOUT, RefreshConfig, RefreshManager, RefreshMode};
use crate::store::{
    AccountRecord, AccountState, AccountSummary, ImportBatch, PoolStore, QuarantineRequest,
    StoreError, Vendor,
};
use crate::usage_fetch::UsageFetcher;
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError, VendorRegistry};

pub const PLUGIN_ID: &str = "dyna.model-pool";
pub const PLUGIN_VERSION: &str = "0.1.0";
pub const SERVICE_NAME: &str = "service.dyna_model_pool";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub use account_switch::ACCOUNT_SWITCH_TOPIC;

#[derive(Debug, Deserialize)]
struct SessionClosedEvent {
    #[serde(default)]
    closed: Vec<String>,
}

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
    ctx: ContextCell,
    signin: Mutex<signin::SignInView>,
    api_keys: Mutex<api_keys::ApiKeysView>,
    account_sources: RwLock<Vec<String>>,
    pending_key_signin: Mutex<Option<account_sources::PendingKeySignIn>>,
    transient_backoffs: [Duration; 2],
}

impl Default for DynaModelPoolPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl DynaModelPoolPlugin {
    pub fn new() -> Self {
        let store = Arc::new(PoolStore::new(ContextCell::new()));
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
        let ctx = store.context().clone();
        let usage = UsageFetcher::new(Arc::clone(&quota), Arc::clone(&refresh), ctx.clone());
        Self {
            store,
            refresh,
            quota,
            oauth,
            usage,
            ctx,
            vendors: RwLock::new(vendors),
            signin: Mutex::new(signin::SignInView::default()),
            api_keys: Mutex::new(api_keys::ApiKeysView::default()),
            account_sources: RwLock::new(Vec::new()),
            pending_key_signin: Mutex::new(None),
            transient_backoffs: account_switch::DEFAULT_TRANSIENT_BACKOFFS,
        }
    }

    #[cfg(test)]
    pub(crate) fn without_transient_backoff(mut self) -> Self {
        self.transient_backoffs = [Duration::ZERO; 2];
        self
    }

    pub fn context_cell(&self) -> &ContextCell {
        &self.ctx
    }

    pub async fn import(&self, batch: ImportBatch) -> Result<(), StoreError> {
        self.store.import(batch).await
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
            "activate_account" => self.handle_activate_account(input).await,
            "delete_account" => self.handle_delete_account(input).await,
            "get_preference" => self.handle_get_preference(input),
            "set_preference" => self.handle_set_preference(input).await,
            "clear_preference" => self.handle_clear_preference(input).await,
            "set_soft_pin" => self.handle_set_soft_pin(input),
            "clear_soft_pin" => self.handle_clear_soft_pin(input),
            "routing_snapshot" => self.handle_routing_snapshot(input),
            "quota_status" => self.handle_quota_status(input).await,
            "add_key" => self.handle_add_key(input).await,
            "render_ui" => self.handle_render_ui(input).await,
            "ui_action" => self.handle_ui_action(input).await,
            other => self.dispatch_account_source(other, input).await,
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
        if let Some(session_id) = account_switch::continuing_session_id(&req)
            && let Some(affinity_id) = self
                .store
                .get_session_affinity(&session_id, vendor)
                .map_err(store_to_kernel_err)?
        {
            let route = account_switch::ContinuingRoute {
                vendor,
                session_id: &session_id,
                affinity_id: &affinity_id,
            };
            return self.execute_continuing_complete(route, adapter, req).await;
        }
        self.execute_free_complete(vendor, adapter, req).await
    }

    async fn execute_free_complete(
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
                    self.record_success(adapter, &account, req.stream_session_id.as_deref())
                        .await;
                    return Ok(res);
                }
                Err(err) => {
                    let retryable = self
                        .handle_complete_error(adapter, &account, &route.model, &err)
                        .await?;
                    if !retryable {
                        return Err(vendor_to_kernel_err(err));
                    }
                    last_err = Some(err);
                    tried.insert(account.id);
                }
            }
        }
    }

    async fn record_success(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        session_id: Option<&str>,
    ) {
        if let Some(session_id) = session_id {
            let _ = self
                .quota
                .bind_session_affinity(session_id, account.vendor, &account.id, now_unix_secs())
                .await;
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
        let active =
            if account.grant.expires_at <= now.saturating_add(self.refresh.fresh_margin_secs()) {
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
                    expected_access_token: active.grant.access_token.clone(),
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

    async fn handle_complete_error(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        model: &str,
        err: &VendorError,
    ) -> Result<bool, KernelError> {
        let class = adapter.classify_error(err);
        match class {
            ErrorClassification::QuotaRefusal { .. }
            | ErrorClassification::Cooldown { .. }
            | ErrorClassification::Quarantine { .. } => {
                self.record_failure(adapter, account, model, class).await
            }
            ErrorClassification::Unauthorized | ErrorClassification::Transient => Ok(true),
            ErrorClassification::Fatal => Ok(false),
        }
    }

    async fn quarantine_after_failure(
        &self,
        account: &AccountRecord,
        state: AccountState,
        reason: String,
        now: i64,
    ) {
        let _ = self
            .store
            .quarantine_account(QuarantineRequest {
                id: account.id.clone(),
                failed_access_token: account.grant.access_token.clone(),
                state,
                reason,
                now,
            })
            .await;
    }

    async fn record_failure(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        model: &str,
        class: ErrorClassification,
    ) -> Result<bool, KernelError> {
        let now = now_unix_secs();
        let lock = self
            .store
            .account_lock(&account.id)
            .map_err(store_to_kernel_err)?;
        let _guard = lock.lock().await;
        let current = self
            .store
            .has_access_token(&account.id, &account.grant.access_token)
            .map_err(store_to_kernel_err)?;
        if !current {
            return Ok(true);
        }
        let scope = |model_scoped: bool| if model_scoped { Some(model) } else { None };
        match class {
            ErrorClassification::QuotaRefusal {
                retry_after,
                model_scoped,
            } => {
                let reset_at = retry_after.map(|after| {
                    now.saturating_add(i64::try_from(after.as_secs()).unwrap_or(i64::MAX))
                });
                self.quota
                    .record_refusal(&account.id, scope(model_scoped), reset_at, now)
                    .map_err(quota_to_kernel_err)?;
                self.usage.fetch_after_refusal(Arc::clone(adapter), account);
            }
            ErrorClassification::Cooldown {
                duration,
                model_scoped,
            } => {
                self.quota
                    .record_cooldown(&account.id, scope(model_scoped), duration)
                    .map_err(quota_to_kernel_err)?;
            }
            ErrorClassification::Quarantine { permanent, reason } => {
                let state = if permanent {
                    AccountState::SignInExpired
                } else {
                    AccountState::Quarantined
                };
                self.quarantine_after_failure(account, state, reason, now)
                    .await;
            }
            ErrorClassification::Unauthorized
            | ErrorClassification::Transient
            | ErrorClassification::Fatal => {}
        }
        Ok(true)
    }

    fn adapter_for(&self, vendor: Vendor) -> Result<Arc<dyn VendorAdapter>, KernelError> {
        let guard = self
            .vendors
            .read()
            .map_err(|_| KernelError::plugin("lock_poisoned", "vendor registry lock poisoned"))?;
        guard.get(vendor).ok_or_else(|| {
            KernelError::plugin(
                "unknown_vendor",
                format!("no adapter for vendor '{vendor:?}'"),
            )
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

    async fn handle_activate_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        let updated = self
            .store
            .activate_account(&req.account_id, now_unix_secs())
            .await
            .map_err(store_to_kernel_err)?;
        Payload::json(&updated.summary())
    }

    async fn handle_delete_account(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: AccountIdReq = input.parse_json()?;
        self.store
            .delete_account(&req.account_id)
            .await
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

    async fn handle_set_preference(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: SetPreferenceReq = input.parse_json()?;
        self.store
            .set_preference(req.vendor, &req.account_id)
            .await
            .map_err(store_to_kernel_err)?;
        Payload::json(&PreferenceRes {
            vendor: req.vendor,
            preferred_account_id: Some(req.account_id),
        })
    }

    async fn handle_clear_preference(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: VendorReq = input.parse_json()?;
        self.store
            .clear_preference(req.vendor)
            .await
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
            let _ = self.quota.clear_readings(account_id);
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
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE_NAME)?;
            self.ctx.set(ctx.clone());
            let skipped = self.store.load().await.map_err(store_to_kernel_err)?;
            for id in &skipped {
                eprintln!(
                    "[{PLUGIN_ID}][warn] account {id} has a value this build cannot read; its keys were left as they are"
                );
            }
            ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            home_card::register(&ctx).await;
            accounts::register(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self.ctx.take();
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

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_SESSION_CLOSED {
                return Ok(());
            }
            let event: SessionClosedEvent = data.parse_json()?;
            for session_id in event.closed {
                let _ = self.store.clear_session(&session_id).await;
            }
            Ok(())
        })
    }
}

fn resolve_vendor(req: &CompleteReq) -> Result<Vendor, KernelError> {
    let provider = req.config.provider.trim();
    match provider {
        "anthropic" => Ok(Vendor::Claude),
        "openai" => Ok(Vendor::Codex),
        "opencode-go" => Ok(Vendor::OpenCodeGo),
        _ => Err(KernelError::plugin(
            "unknown_vendor",
            format!(
                "cannot resolve vendor for provider '{provider}' model '{}'",
                req.config.model
            ),
        )),
    }
}

fn store_to_kernel_err(err: StoreError) -> KernelError {
    let code = match &err {
        StoreError::NotFound(_) => "not_found",
        StoreError::InvalidState { .. } | StoreError::InvalidAccountState(_) => "invalid_state",
        StoreError::IdentityMismatch { .. } => "identity_mismatch",
        StoreError::VendorMismatch { .. } => "vendor_mismatch",
        StoreError::InvalidVendor(_) => "invalid_vendor",
        StoreError::AlreadyImported => "already_imported",
        StoreError::Storage(_)
        | StoreError::Encode(_)
        | StoreError::NotMounted
        | StoreError::LockPoisoned => "store_error",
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
