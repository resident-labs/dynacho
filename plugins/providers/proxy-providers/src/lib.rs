mod add_key;
mod complete;
pub mod context_cell;
pub mod http_client;
mod line_buffer;
pub mod oauth;
pub mod refresh;
mod signin;
mod stop_watch;
pub mod store;
pub mod stream_draft;
mod usage_sync;
pub mod vendor;
mod vendor_callbacks;

#[cfg(test)]
mod add_key_tests;
#[cfg(test)]
mod http_client_tests;
#[cfg(test)]
mod oauth_tests;
#[cfg(test)]
mod plugin_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod stream_draft_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod usage_sync_tests;

use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, ReservedAccountId};
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Deserialize;

use crate::context_cell::ContextCell;
use crate::oauth::{OAuthError, OAuthManager, StartSignInReq, SubmitCallbackReq};
use crate::refresh::{DEFAULT_SHUTDOWN_DRAIN_TIMEOUT, RefreshConfig, RefreshManager};
use crate::store::{ImportGrant, PoolStore, StoreError, Vendor};
use crate::vendor::{VendorAdapter, VendorError, VendorRegistry};

pub const PLUGIN_ID: &str = "dyna.model-pool";
pub const PLUGIN_VERSION: &str = "0.1.0";
pub const SERVICE_NAME: &str = "service.dyna_model_pool";

#[derive(Debug, Deserialize)]
struct AttemptIdReq {
    attempt_id: String,
}

pub struct DynaModelPoolPlugin {
    store: Arc<PoolStore>,
    refresh: Arc<RefreshManager>,
    oauth: Arc<OAuthManager>,
    vendors: RwLock<VendorRegistry>,
    ctx: ContextCell,
    signin: Mutex<Option<signin::PendingSignIn>>,
    pending_key_signin: Mutex<Option<vendor_callbacks::PendingKeySignIn>>,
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
        Self::with_parts(store, refresh, VendorRegistry::with_placeholders())
    }

    pub fn with_parts(
        store: Arc<PoolStore>,
        refresh: Arc<RefreshManager>,
        vendors: VendorRegistry,
    ) -> Self {
        let oauth = Arc::new(OAuthManager::new(Arc::clone(&store)));
        let ctx = store.context().clone();
        Self {
            store,
            refresh,
            oauth,
            ctx,
            vendors: RwLock::new(vendors),
            signin: Mutex::new(None),
            pending_key_signin: Mutex::new(None),
        }
    }

    pub fn context_cell(&self) -> &ContextCell {
        &self.ctx
    }

    pub async fn import_grants(&self, grants: &[ImportGrant]) -> Result<(), StoreError> {
        self.store.import_grants(grants).await
    }

    pub fn store(&self) -> &Arc<PoolStore> {
        &self.store
    }

    pub fn refresh(&self) -> &Arc<RefreshManager> {
        &self.refresh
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
            "add_key" => self.handle_add_key(input).await,
            other => self.dispatch_vendor_callback(other, input).await,
        }
    }

    async fn handle_complete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: CompleteReq = input.parse_json()?;
        let vendor = resolve_vendor(&req)?;
        let adapter = self.adapter_for(vendor)?;
        let res = self.execute_complete(vendor, &adapter, req).await?;
        Payload::json(&res)
    }

    pub(crate) fn adapter_for(&self, vendor: Vendor) -> Result<Arc<dyn VendorAdapter>, KernelError> {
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

    pub(crate) async fn handle_oauth_start(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: StartSignInReq = input.parse_json()?;
        let adapter = self.adapter_for(req.vendor)?;
        let res = self
            .oauth
            .start_sign_in(req, adapter.as_ref(), now_unix_secs())
            .await
            .map_err(oauth_to_kernel_err)?;
        Payload::json(&res)
    }

    pub(crate) async fn handle_oauth_callback(
        &self,
        input: Payload,
    ) -> Result<Payload, KernelError> {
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
            let _ = self.refresh.reset_backoff(account_id);
            if let Some(ctx) = self.ctx.get() {
                usage_sync::sync_account_by_id(&ctx, &self.store, account_id).await;
            }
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
}

impl PluginInstance for DynaModelPoolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: PLUGIN_VERSION.to_owned(),
            provides: vec![SERVICE_NAME.to_owned()],
            requires: vec![services::STORAGE.to_owned(), ACCOUNTS_SERVICE.to_owned()],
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
            vendor_callbacks::register_providers(&ctx).await;
            usage_sync::sync_all_accounts(&ctx, &self.store).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if let Some(ctx) = self.ctx.take() {
                vendor_callbacks::unregister_providers(&ctx).await;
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

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn now_unix_secs() -> i64 {
    now_unix_ms() / 1000
}

fn resolve_vendor(req: &CompleteReq) -> Result<Vendor, KernelError> {
    let provider = req.config.provider.trim();
    match provider {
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
        StoreError::InvalidVendor(_) => "invalid_vendor",
        StoreError::InvalidAccountState(_) => "invalid_state",
        StoreError::AlreadyImported => "already_imported",
        StoreError::Storage(_)
        | StoreError::Encode(_)
        | StoreError::NotMounted
        | StoreError::LockPoisoned => "store_error",
    };
    KernelError::plugin(code, err.to_string())
}

fn oauth_to_kernel_err(err: OAuthError) -> KernelError {
    let code = match &err {
        OAuthError::InvalidLabel | OAuthError::MissingCode | OAuthError::StateMismatch => "invalid",
        OAuthError::AttemptNotFound(_) => "not_found",
        OAuthError::AttemptExpired => "expired",
        OAuthError::WrongAccount => "wrong_account",
        OAuthError::ReservedAccountId(_) => ReservedAccountId::CODE,
        OAuthError::AttemptInactive
        | OAuthError::ReconnectUnavailable(_)
        | OAuthError::TooManyAttempts => "conflict",
        OAuthError::Store(_) => "store_error",
        OAuthError::Vendor(_) => "oauth_error",
        OAuthError::ExchangeTimedOut => "oauth_exchange_timeout",
        OAuthError::ExchangeUnavailable => "oauth_exchange_unavailable",
        OAuthError::LockPoisoned => "lock_poisoned",
    };
    KernelError::plugin(code, err.to_string())
}

fn vendor_error_code(err: &VendorError) -> &'static str {
    match err {
        VendorError::HttpStatus { .. } => "upstream_http",
        VendorError::InvalidGrant { .. } => "invalid_grant",
        VendorError::Network(_) | VendorError::ExchangeTimedOut => "network_error",
        VendorError::NotImplemented(_) => "not_implemented",
        VendorError::Other(_) | VendorError::InvalidExchangeResponse(_) => "vendor_error",
    }
}

fn vendor_to_kernel_err(err: VendorError) -> KernelError {
    KernelError::plugin(vendor_error_code(&err), err.to_string())
}
