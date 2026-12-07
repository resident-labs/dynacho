use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, SET_ACCOUNT_STATE, SetAccountStateReq};
use nacho_kernel::Payload;
use thiserror::Error;
use tokio::sync::Notify;

use crate::store::{AccountRecord, AccountState, PoolStore, SecretString, StoreError};
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};

pub const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
pub const DEFAULT_FRESH_MARGIN_SECS: i64 = 300;
pub const DEFAULT_BASE_BACKOFF_SECS: i64 = 30;
pub const DEFAULT_MAX_BACKOFF_SECS: i64 = 3600;

#[derive(Debug, Clone, Copy)]
pub struct RefreshConfig {
    pub fresh_margin_secs: i64,
    pub base_backoff_secs: i64,
    pub max_backoff_secs: i64,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            fresh_margin_secs: DEFAULT_FRESH_MARGIN_SECS,
            base_backoff_secs: DEFAULT_BASE_BACKOFF_SECS,
            max_backoff_secs: DEFAULT_MAX_BACKOFF_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshMode {
    Scheduled,
    OnDemand,
    Force,
    ForceIfUnchanged { expected_access_token: SecretString },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffState {
    pub failures: u32,
    pub next_allowed_at: i64,
}

#[derive(Debug, Error)]
pub enum RefreshError {
    #[error("refresh manager is shutting down")]
    ShuttingDown,

    #[error("account '{account_id}' refresh backed off until {retry_at}")]
    BackedOff { account_id: String, retry_at: i64 },

    #[error("account '{0}' is not active")]
    AccountNotActive(String),

    #[error("account '{account_id}' quarantined ({state:?}): {reason}")]
    Quarantined {
        account_id: String,
        state: AccountState,
        reason: String,
    },

    #[error("durable token save failed: {0}")]
    PersistFailed(#[from] StoreError),

    #[error("vendor refresh failed: {0}")]
    Vendor(#[from] VendorError),

    #[error("refresh lock poisoned")]
    LockPoisoned,
}

pub struct RefreshManager {
    store: Arc<PoolStore>,
    config: RefreshConfig,
    backoff: StdMutex<HashMap<String, BackoffState>>,
    draining: AtomicBool,
    in_flight: AtomicUsize,
    idle_notify: Notify,
}

impl RefreshManager {
    pub fn new(store: Arc<PoolStore>, config: RefreshConfig) -> Self {
        Self {
            store,
            config,
            backoff: StdMutex::new(HashMap::new()),
            draining: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            idle_notify: Notify::new(),
        }
    }

    pub fn fresh_margin_secs(&self) -> i64 {
        self.config.fresh_margin_secs
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn in_flight_refreshes(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub fn backoff_state(&self, account_id: &str) -> Result<Option<BackoffState>, RefreshError> {
        let map = self
            .backoff
            .lock()
            .map_err(|_| RefreshError::LockPoisoned)?;
        Ok(map.get(account_id).cloned())
    }

    pub fn reset_backoff(&self, account_id: &str) -> Result<(), RefreshError> {
        let mut map = self
            .backoff
            .lock()
            .map_err(|_| RefreshError::LockPoisoned)?;
        map.remove(account_id);
        Ok(())
    }

    pub fn evict_account(&self, account_id: &str) -> Result<(), RefreshError> {
        self.reset_backoff(account_id)
    }

    pub async fn begin_shutdown_drain(&self, timeout: Duration) -> bool {
        self.draining.store(true, Ordering::SeqCst);
        let wait = async {
            loop {
                let notified = self.idle_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.in_flight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }

    pub async fn refresh_account(
        &self,
        account_id: &str,
        adapter: &dyn VendorAdapter,
        mode: RefreshMode,
        now: i64,
    ) -> Result<AccountRecord, RefreshError> {
        let _drain_guard = self.admit_refresh(&mode)?;
        let lock = self.store.account_lock(account_id)?;
        let _guard = lock.lock().await;
        self.execute_locked_refresh(account_id, adapter, &mode, now)
            .await
    }

    async fn execute_locked_refresh(
        &self,
        account_id: &str,
        adapter: &dyn VendorAdapter,
        mode: &RefreshMode,
        now: i64,
    ) -> Result<AccountRecord, RefreshError> {
        let account = self
            .store
            .get_account(account_id)?
            .ok_or_else(|| StoreError::NotFound(account_id.to_owned()))?;
        if should_skip_refresh(&account, mode, now, self.config.fresh_margin_secs) {
            return Ok(account);
        }
        if *mode == RefreshMode::Scheduled {
            self.check_backoff(account_id, now)?;
        }
        match adapter.refresh(&account).await {
            Ok(outcome) => {
                let saved = self
                    .persist_outcome(&account, outcome.grant, outcome.vendor_meta_json, now)
                    .await?;
                self.reset_backoff(account_id)?;
                if let Some(ctx) = self.store.context().get() {
                    crate::usage_sync::sync_account_by_id(&ctx, &self.store, account_id).await;
                }
                Ok(saved)
            }
            Err(err) => self.handle_refresh_error(&account, adapter, err, now).await,
        }
    }

    async fn persist_outcome(
        &self,
        account: &AccountRecord,
        grant: crate::store::TokenGrant,
        vendor_meta_json: Option<String>,
        now: i64,
    ) -> Result<AccountRecord, RefreshError> {
        let saved = match self.store.save_grant(&account.id, grant).await {
            Ok(record) => record,
            Err(err) => {
                let _ = self.record_backoff(&account.id, now);
                return Err(RefreshError::PersistFailed(err));
            }
        };
        if let Some(meta) = vendor_meta_json
            && let Ok(updated) = self.store.update_vendor_meta(&saved.id, meta).await
        {
            return Ok(updated);
        }
        Ok(saved)
    }

    async fn handle_refresh_error(
        &self,
        account: &AccountRecord,
        adapter: &dyn VendorAdapter,
        err: VendorError,
        now: i64,
    ) -> Result<AccountRecord, RefreshError> {
        if let ErrorClassification::Quarantine { permanent, reason } = adapter.classify_error(&err)
        {
            let state = if permanent {
                AccountState::SignInExpired
            } else {
                AccountState::Quarantined
            };
            if !self
                .store
                .has_access_token(&account.id, &account.grant.access_token)?
            {
                return self.current_record(account);
            }
            if let Some(ctx) = self.store.context().get() {
                let req = SetAccountStateReq {
                    account_id: account.id.clone(),
                    state,
                    reason: Some(reason.clone()),
                };
                if let Ok(payload) = Payload::json(&req)
                    && ctx
                        .call_service(ACCOUNTS_SERVICE, SET_ACCOUNT_STATE, payload)
                        .await
                        .is_ok()
                {
                    crate::usage_sync::sync_account_by_id(&ctx, &self.store, &account.id).await;
                }
            }
            self.reset_backoff(&account.id)?;
            return Err(RefreshError::Quarantined {
                account_id: account.id.clone(),
                state,
                reason,
            });
        }
        self.record_backoff(&account.id, now)?;
        Err(RefreshError::Vendor(err))
    }

    fn current_record(&self, account: &AccountRecord) -> Result<AccountRecord, RefreshError> {
        Ok(self
            .store
            .get_account(&account.id)?
            .unwrap_or_else(|| account.clone()))
    }

    fn admit_refresh(&self, mode: &RefreshMode) -> Result<InFlightDrainGuard<'_>, RefreshError> {
        if *mode == RefreshMode::Scheduled && self.draining.load(Ordering::SeqCst) {
            return Err(RefreshError::ShuttingDown);
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = InFlightDrainGuard { manager: self };
        if *mode == RefreshMode::Scheduled && self.draining.load(Ordering::SeqCst) {
            drop(guard);
            return Err(RefreshError::ShuttingDown);
        }
        Ok(guard)
    }

    fn check_backoff(&self, account_id: &str, now: i64) -> Result<(), RefreshError> {
        let map = self
            .backoff
            .lock()
            .map_err(|_| RefreshError::LockPoisoned)?;
        if let Some(state) = map.get(account_id)
            && now < state.next_allowed_at
        {
            return Err(RefreshError::BackedOff {
                account_id: account_id.to_owned(),
                retry_at: state.next_allowed_at,
            });
        }
        Ok(())
    }

    fn record_backoff(&self, account_id: &str, now: i64) -> Result<(), RefreshError> {
        let mut map = self
            .backoff
            .lock()
            .map_err(|_| RefreshError::LockPoisoned)?;
        let entry = map.entry(account_id.to_owned()).or_insert(BackoffState {
            failures: 0,
            next_allowed_at: now,
        });
        entry.failures = entry.failures.saturating_add(1);
        let shift = entry.failures.saturating_sub(1).min(16);
        let factor = 1_i64.checked_shl(shift).unwrap_or(i64::MAX);
        let delay = self
            .config
            .base_backoff_secs
            .saturating_mul(factor)
            .min(self.config.max_backoff_secs);
        entry.next_allowed_at = now.saturating_add(delay);
        Ok(())
    }
}

fn should_skip_refresh(
    account: &AccountRecord,
    mode: &RefreshMode,
    now: i64,
    fresh_margin_secs: i64,
) -> bool {
    match mode {
        RefreshMode::Force => false,
        RefreshMode::ForceIfUnchanged {
            expected_access_token,
        } => &account.grant.access_token != expected_access_token,
        RefreshMode::Scheduled | RefreshMode::OnDemand => {
            account.grant.expires_at > now.saturating_add(fresh_margin_secs)
        }
    }
}

struct InFlightDrainGuard<'a> {
    manager: &'a RefreshManager,
}

impl Drop for InFlightDrainGuard<'_> {
    fn drop(&mut self) {
        if self.manager.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.manager.idle_notify.notify_waiters();
        }
    }
}
