use nacho_kernel::{KernelError, Payload};
use serde::{Deserialize, Serialize};

use crate::quota::{BalanceState, QuotaReading, QuotaWindow, REFUSAL_WINDOW_SECS, now_unix_secs};
use crate::store::{AccountState, AccountSummary, Vendor};
use crate::{DynaModelPoolPlugin, store_to_kernel_err};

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
        REFUSAL_WINDOW_SECS => "refused".to_owned(),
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
            .map(|r| {
                r.windows
                    .iter()
                    .filter(|w| r.window_counts(w, now))
                    .map(|w| window_status(w, now))
                    .collect()
            })
            .unwrap_or_default(),
        balance: reading.map(|r| r.balance),
        observed_at: reading.map_or(0, |r| r.observed_at),
        error,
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
                let reading = self.quota.get_reading(&summary.id, now).ok().flatten();
                account_quota(
                    summary,
                    reading.as_ref(),
                    errors.get(&summary.id).cloned(),
                    now,
                )
            })
            .collect())
    }

    async fn fetch_active_usage(&self) -> Result<(), KernelError> {
        let accounts = self
            .store
            .list_accounts(None)
            .map_err(store_to_kernel_err)?;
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
