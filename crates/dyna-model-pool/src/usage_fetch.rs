use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_kernel::Payload;
use serde_json::json;

use crate::context_cell::ContextCell;
use crate::quota::{QuotaRouter, REFRESH_INTERVAL_SECS, now_unix_secs};
use crate::refresh::{RefreshManager, RefreshMode};
use crate::store::AccountRecord;
use crate::vendor::VendorAdapter;
use crate::{PLUGIN_ID, vendor_error_code};

#[derive(Clone, Copy)]
struct Attempt {
    at: i64,
    forced: bool,
}

#[derive(Clone)]
pub(crate) struct UsageFetcher {
    pub quota: Arc<QuotaRouter>,
    pub refresh: Arc<RefreshManager>,
    pub ctx: ContextCell,
    errors: Arc<Mutex<HashMap<String, String>>>,
    attempts: Arc<Mutex<HashMap<String, Attempt>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl UsageFetcher {
    pub(crate) fn new(
        quota: Arc<QuotaRouter>,
        refresh: Arc<RefreshManager>,
        ctx: ContextCell,
    ) -> Self {
        Self {
            quota,
            refresh,
            ctx,
            errors: Arc::new(Mutex::new(HashMap::new())),
            attempts: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub(crate) fn errors(&self) -> HashMap<String, String> {
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn fetch(&self, adapter: &dyn VendorAdapter, account: &AccountRecord) {
        let outcome = self.read_usage(adapter, account).await;
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        match outcome {
            Ok(()) => {
                errors.remove(&account.id);
            }
            Err(code) => {
                errors.insert(account.id.clone(), code.to_owned());
            }
        }
    }

    async fn read_usage(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
    ) -> Result<(), &'static str> {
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
        let reading = adapter
            .fetch_usage(&active)
            .await
            .map_err(|e| vendor_error_code(&e))?;
        self.quota
            .publish_reading(&active.id, reading)
            .map_err(|_| "quota_store")?;
        Ok(())
    }

    pub(crate) async fn notify_ui(&self) {
        let data = json!({ "kind": "model_pool.usage", "plugin_id": PLUGIN_ID });
        if let Some(ctx) = self.ctx.get()
            && let Ok(payload) = Payload::json(&data)
        {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
    }

    pub(crate) fn refresh_if_stale(&self, adapter: Arc<dyn VendorAdapter>, account: AccountRecord) {
        let now = now_unix_secs();
        let fresh = self
            .quota
            .get_reading(&account.id, now)
            .ok()
            .flatten()
            .is_some_and(|reading| reading.is_fresh(now));
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if fresh || !self.claim(&account.id, now, false) {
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
            fetcher.notify_ui().await;
        });
    }

    pub(crate) fn forget(&self, account_id: &str) {
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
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
