use std::time::Duration;

use crate::quota::{
    QuotaError, QuotaHealth, QuotaRouter, QuotaState, RoutingPolicy, active_cooldown_remaining_ms,
    compute_jitter, compute_rank, freshly_spent, now_unix_ms, reading_for_account,
};
use crate::store::{AccountRecord, AccountState, Vendor};

#[derive(Debug, Clone)]
pub enum ContinuingAccountStatus {
    Ready(AccountRecord),
    Cooldown { retry_after: Duration },
    Unusable(QuotaError),
}

impl QuotaRouter {
    pub fn continuing_account_status(
        &self,
        vendor: Vendor,
        model: &str,
        account_id: &str,
        now_ms: i64,
    ) -> Result<ContinuingAccountStatus, QuotaError> {
        let Some(acc) = self.store.get_account(account_id)? else {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                vendor,
            )));
        };
        if acc.vendor != vendor || acc.state != AccountState::Active {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                vendor,
            )));
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        if let Some(rem_ms) = active_cooldown_remaining_ms(&state, &acc.id, model, now_ms) {
            let ms = u64::try_from(rem_ms.max(1)).unwrap_or(1);
            return Ok(ContinuingAccountStatus::Cooldown {
                retry_after: Duration::from_millis(ms),
            });
        }
        let now_secs = now_ms / 1000;
        if let Some(recovery) = freshly_spent(&state, &acc, model, now_secs) {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::AllSpent {
                retry_after: recovery_retry_after(recovery, now_secs),
            }));
        }
        let rank = compute_rank(
            reading_for_account(&state, &acc),
            model,
            now_secs,
            RoutingPolicy::failover(),
        );
        if rank.health == QuotaHealth::Spent {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::AllSpent {
                retry_after: recovery_retry_after(rank.recovers_at, now_secs),
            }));
        }
        Ok(ContinuingAccountStatus::Ready(acc))
    }

    pub async fn wait_for_continuing_account(
        &self,
        vendor: Vendor,
        model: &str,
        account_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<ContinuingAccountStatus, QuotaError> {
        loop {
            match self.continuing_account_status(vendor, model, account_id, now_unix_ms())? {
                ContinuingAccountStatus::Cooldown { retry_after }
                    if !retry_after.is_zero() && retry_after <= self.admission.max_cooldown =>
                {
                    let delay =
                        retry_after + compute_jitter(retry_after, self.admission.max_jitter);
                    if tokio::time::Instant::now() + delay > deadline {
                        return Ok(ContinuingAccountStatus::Cooldown { retry_after });
                    }
                    tokio::time::sleep(delay).await;
                }
                other => return Ok(other),
            }
        }
    }

    pub fn has_other_eligible_account(
        &self,
        vendor: Vendor,
        model: &str,
        exclude_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let accounts = self.store.list_accounts(Some(vendor))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(accounts.iter().any(|acc| {
            acc.id != exclude_id
                && is_eligible_candidate(&state, acc, model, now_ms, RoutingPolicy::failover())
        }))
    }

    pub fn is_soft_pin_eligible(
        &self,
        vendor: Vendor,
        model: &str,
        pin_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let Some(acc) = self.store.get_account(pin_id)? else {
            return Ok(false);
        };
        if acc.vendor != vendor {
            return Ok(false);
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        Ok(is_eligible_candidate(
            &state,
            &acc,
            model,
            now_ms,
            RoutingPolicy::gates(),
        ))
    }
}

fn is_eligible_candidate(
    state: &QuotaState,
    acc: &AccountRecord,
    model: &str,
    now_ms: i64,
    policy: RoutingPolicy,
) -> bool {
    if acc.state != AccountState::Active {
        return false;
    }
    if active_cooldown_remaining_ms(state, &acc.id, model, now_ms).is_some() {
        return false;
    }
    let now_secs = now_ms / 1000;
    if freshly_spent(state, acc, model, now_secs).is_some() {
        return false;
    }
    compute_rank(reading_for_account(state, acc), model, now_secs, policy).health
        == QuotaHealth::Clear
}

fn recovery_retry_after(recovery: Option<i64>, now_secs: i64) -> Option<Duration> {
    recovery.and_then(|rec| {
        u64::try_from(rec.saturating_sub(now_secs))
            .ok()
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
    })
}
