use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, AccountReadingEntry, AccountUsageError, PUBLISH_READING, PublishReadingReq,
    QuotaReading,
};
use nacho_kernel::Payload;

use crate::context_cell::ContextCell;
use crate::now_unix_secs;
use crate::refresh::{RefreshManager, RefreshMode};
use crate::store::{AccountRecord, PoolStore};
use crate::vendor::VendorAdapter;
use crate::vendor_error_code;

const REFRESH_INTERVAL_SECS: i64 = 10 * 60;

#[derive(Clone, Copy)]
struct Attempt {
    at: i64,
    forced: bool,
}

#[derive(Clone)]
pub(crate) struct UsageFetcher {
    pub store: Arc<PoolStore>,
    pub refresh: Arc<RefreshManager>,
    pub ctx: ContextCell,
    attempts: Arc<Mutex<HashMap<String, Attempt>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl UsageFetcher {
    pub(crate) fn new(
        store: Arc<PoolStore>,
        refresh: Arc<RefreshManager>,
        ctx: ContextCell,
    ) -> Self {
        Self {
            store,
            refresh,
            ctx,
            attempts: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub(crate) async fn fetch(&self, adapter: &dyn VendorAdapter, account: &AccountRecord) {
        if let Ok(reading) = self.read_usage(adapter, account).await {
            self.publish(&account.id, reading).await;
        }
    }

    pub(crate) async fn read_usage(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
    ) -> Result<QuotaReading, &'static str> {
        let now = now_unix_secs();
        let margin = self.refresh.fresh_margin_secs();
        let active = if account.grant.expires_at <= now.saturating_add(margin) {
            self.refresh
                .refresh_account(&account.id, adapter, RefreshMode::OnDemand, now)
                .await
                .unwrap_or_else(|_| account.clone())
        } else {
            account.clone()
        };
        adapter
            .fetch_usage(&active)
            .await
            .map_err(|e| vendor_error_code(&e))
    }

    pub(crate) async fn refresh_accounts(
        &self,
        adapter: &dyn VendorAdapter,
        account_ids: &[String],
    ) -> (Vec<AccountReadingEntry>, Vec<AccountUsageError>) {
        let mut readings = Vec::new();
        let mut errors = Vec::new();
        for account_id in account_ids {
            let Ok(Some(account)) = self.store.get_account(account_id) else {
                continue;
            };
            match self.read_usage(adapter, &account).await {
                Ok(reading) => readings.push(AccountReadingEntry {
                    account_id: account_id.clone(),
                    reading,
                }),
                Err(code) => errors.push(AccountUsageError {
                    account_id: account_id.clone(),
                    code: code.to_owned(),
                }),
            }
        }
        (readings, errors)
    }

    pub(crate) async fn publish(&self, account_id: &str, reading: QuotaReading) {
        let Some(ctx) = self.ctx.get() else {
            return;
        };
        let req = PublishReadingReq {
            account_id: account_id.to_owned(),
            reading,
        };
        if let Ok(payload) = Payload::json(&req) {
            let _ = ctx
                .call_service(ACCOUNTS_SERVICE, PUBLISH_READING, payload)
                .await;
        }
    }

    pub(crate) fn refresh_if_stale(&self, adapter: Arc<dyn VendorAdapter>, account: AccountRecord) {
        let now = now_unix_secs();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !self.claim(&account.id, now, false) {
            return;
        }
        self.spawn(runtime, adapter, account);
    }

    pub(crate) fn fetch_after_refusal(
        &self,
        adapter: Arc<dyn VendorAdapter>,
        account: &AccountRecord,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.claim(&account.id, now_unix_secs(), true) {
            self.spawn(runtime, adapter, account.clone());
        }
    }

    fn spawn(
        &self,
        runtime: tokio::runtime::Handle,
        adapter: Arc<dyn VendorAdapter>,
        account: AccountRecord,
    ) {
        let fetcher = self.clone();
        runtime.spawn(async move {
            fetcher.fetch(adapter.as_ref(), &account).await;
            fetcher
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&account.id);
        });
    }

    pub(crate) fn forget(&self, account_id: &str) {
        self.attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
    }

    fn claim(&self, account_id: &str, now: i64, forced: bool) -> bool {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.contains(account_id) {
            return false;
        }
        let last = attempts.get(account_id).copied();
        let recent = |last: Attempt| now.saturating_sub(last.at) < REFRESH_INTERVAL_SECS;
        let blocked = match last {
            Some(last) if forced => last.forced && recent(last),
            Some(last) => recent(last),
            None => false,
        };
        if blocked {
            return false;
        }
        attempts.insert(account_id.to_owned(), Attempt { at: now, forced });
        in_flight.insert(account_id.to_owned());
        true
    }
}
