use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_kernel::{Context, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::quota::{
    BalanceState, QuotaReading, QuotaRouter, QuotaWindow, REFRESH_INTERVAL_SECS, now_unix_secs,
};
use crate::refresh::{RefreshManager, RefreshMode};
use crate::store::{AccountRecord, AccountState, AccountSummary, Vendor};
use crate::vendor::VendorAdapter;
use crate::{DynaModelPoolPlugin, PLUGIN_ID, store_to_kernel_err, vendor_error_code};

const FIVE_HOUR_SECS: i64 = 18_000;
const WEEK_SECS: i64 = 604_800;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct QuotaStatusReq {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowStatus {
    pub name: String,
    pub model: Option<String>,
    pub used_percent: f64,
    pub elapsed_percent: Option<f64>,
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountQuota {
    pub account_id: String,
    pub label: String,
    pub vendor: Vendor,
    pub state: AccountState,
    pub windows: Vec<WindowStatus>,
    pub balance: Option<BalanceState>,
    pub observed_at: i64,
    pub error: Option<String>,
}

fn window_name(window_secs: i64) -> String {
    match window_secs {
        FIVE_HOUR_SECS => "5-hour".to_owned(),
        WEEK_SECS => "weekly".to_owned(),
        secs => format!("{}h", secs / 3600),
    }
}

fn elapsed_percent(window: &QuotaWindow, now: i64) -> Option<f64> {
    let reset_at = window.reset_at?;
    if window.window_secs <= 0 {
        return None;
    }
    let remaining = reset_at.saturating_sub(now).clamp(0, window.window_secs);
    Some((window.window_secs - remaining) as f64 * 100.0 / window.window_secs as f64)
}

fn window_status(window: &QuotaWindow, now: i64) -> WindowStatus {
    WindowStatus {
        name: window_name(window.window_secs),
        model: window.model.clone(),
        used_percent: window.used_percent,
        elapsed_percent: elapsed_percent(window, now),
        reset_at: window.reset_at,
    }
}

pub(crate) fn account_quota(
    account: &AccountSummary,
    reading: Option<&QuotaReading>,
    error: Option<String>,
    now: i64,
) -> AccountQuota {
    AccountQuota {
        account_id: account.id.clone(),
        label: account.label.clone(),
        vendor: account.vendor,
        state: account.state,
        windows: reading
            .map(|r| r.windows.iter().map(|w| window_status(w, now)).collect())
            .unwrap_or_default(),
        balance: reading.map(|r| r.balance),
        observed_at: reading.map_or(0, |r| r.observed_at),
        error,
    }
}

#[derive(Clone)]
pub(crate) struct UsageFetcher {
    pub quota: Arc<QuotaRouter>,
    pub refresh: Arc<RefreshManager>,
    pub ctx: Arc<Mutex<Option<Context>>>,
    errors: Arc<Mutex<HashMap<String, String>>>,
    attempts: Arc<Mutex<HashMap<String, i64>>>,
}

impl UsageFetcher {
    pub(crate) fn new(quota: Arc<QuotaRouter>, refresh: Arc<RefreshManager>) -> Self {
        Self {
            quota,
            refresh,
            ctx: Arc::new(Mutex::new(None)),
            errors: Arc::new(Mutex::new(HashMap::new())),
            attempts: Arc::new(Mutex::new(HashMap::new())),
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
            .publish_reading(&active.id, active.registration_epoch, reading)
            .map_err(|_| "quota_store")?;
        Ok(())
    }

    pub(crate) async fn notify_ui(&self) {
        let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let data = json!({ "kind": "model_pool.usage", "plugin_id": PLUGIN_ID });
        if let Some(ctx) = ctx
            && let Ok(payload) = Payload::json(&data)
        {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
    }

    pub(crate) fn refresh_if_stale(&self, adapter: Arc<dyn VendorAdapter>, account: AccountRecord) {
        let now = now_unix_secs();
        let fresh = self
            .quota
            .get_reading(&account.id, account.registration_epoch, now)
            .ok()
            .flatten()
            .is_some_and(|reading| reading.is_fresh(now));
        if fresh || !self.claim_attempt(&account.id, now) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let fetcher = self.clone();
        runtime.spawn(async move {
            fetcher.fetch(adapter.as_ref(), &account).await;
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
    }

    fn claim_attempt(&self, account_id: &str, now: i64) -> bool {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        let recent = attempts
            .get(account_id)
            .is_some_and(|last| now.saturating_sub(*last) < REFRESH_INTERVAL_SECS);
        if recent {
            return false;
        }
        attempts.insert(account_id.to_owned(), now);
        true
    }
}

impl DynaModelPoolPlugin {
    pub(crate) async fn handle_quota_status(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: QuotaStatusReq = if input.body.is_empty() {
            QuotaStatusReq::default()
        } else {
            input.parse_json()?
        };
        Payload::json(&self.quota_status(req.force).await?)
    }

    pub(crate) async fn quota_status(&self, force: bool) -> Result<Vec<AccountQuota>, KernelError> {
        if force {
            self.fetch_active_usage().await?;
        }
        let now = now_unix_secs();
        let errors = self.usage.errors();
        let summaries = self
            .store
            .list_summaries(None)
            .map_err(store_to_kernel_err)?;
        Ok(summaries
            .iter()
            .map(|summary| {
                let reading = self
                    .quota
                    .get_reading(&summary.id, summary.registration_epoch, now)
                    .ok()
                    .flatten();
                account_quota(summary, reading.as_ref(), errors.get(&summary.id).cloned(), now)
            })
            .collect())
    }

    async fn fetch_active_usage(&self) -> Result<(), KernelError> {
        let accounts = self.store.list_accounts(None).map_err(store_to_kernel_err)?;
        for account in accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
        {
            if let Ok(adapter) = self.adapter_for(account.vendor) {
                self.usage.fetch(adapter.as_ref(), account).await;
            }
        }
        self.usage.notify_ui().await;
        Ok(())
    }
}
