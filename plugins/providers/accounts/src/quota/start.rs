use dyna_accounts_contracts::{
    AccountState, BalanceState, StartAvailability, StartAvailabilityRequest,
};

use super::rank::{
    QuotaHealth, RoutingPolicy, compute_rank, quota_window_applies, reading_is_fresh,
};
use super::{QuotaRouter, active_cooldown_remaining_ms, active_persisted_limit};
use crate::store::AccountRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateStatus {
    Ready,
    Timed(i64),
    Unknown,
}

impl QuotaRouter {
    pub fn start_availability(
        &self,
        req: &StartAvailabilityRequest,
        quota_handoff: bool,
        now_ms: i64,
    ) -> StartAvailability {
        let Some(provider_id) = non_empty(Some(&req.provider_id)) else {
            return StartAvailability::NotDeferred;
        };
        let session_id = non_empty(Some(&req.session_id));
        let owner = non_empty(req.previous_account_id.as_deref())
            .map(str::to_owned)
            .or_else(|| {
                session_id.and_then(|sid| {
                    self.store
                        .get_session_affinity(sid, provider_id)
                        .ok()
                        .flatten()
                })
            });
        if let Some(owner) = owner.as_deref()
            && self.owner_is_paused(owner, provider_id)
        {
            return StartAvailability::NotDeferred;
        }
        let exact = non_empty(req.requested_account_id.as_deref())
            .map(str::to_owned)
            .or_else(|| {
                session_id.and_then(|sid| self.get_soft_pin(sid, provider_id).ok().flatten())
            });
        if let Some(exact) = exact.as_deref() {
            return self.single_account_availability(exact, provider_id, &req.model, now_ms);
        }
        let excluded = non_empty(req.excluded_account_id.as_deref());
        if excluded.is_none() && req.continuing {
            let continuing = if quota_handoff {
                owner.clone()
            } else {
                session_id.and_then(|sid| {
                    self.store
                        .get_session_affinity(sid, provider_id)
                        .ok()
                        .flatten()
                })
            };
            if let Some(continuing) = continuing.as_deref() {
                return self.continuing_availability(continuing, provider_id, &req.model, now_ms);
            }
        }
        self.pool_availability(provider_id, &req.model, excluded, now_ms)
    }

    fn owner_is_paused(&self, owner: &str, provider_id: &str) -> bool {
        self.store
            .get_account(owner)
            .ok()
            .flatten()
            .is_some_and(|acc| {
                acc.provider_id == provider_id
                    && matches!(
                        acc.state,
                        AccountState::Quarantined | AccountState::SignInExpired
                    )
            })
    }

    fn single_account_availability(
        &self,
        account_id: &str,
        provider_id: &str,
        model: &str,
        now_ms: i64,
    ) -> StartAvailability {
        let Ok(Some(account)) = self.store.get_account(account_id) else {
            return StartAvailability::NotDeferred;
        };
        if account.provider_id != provider_id || account.state != AccountState::Active {
            return StartAvailability::NotDeferred;
        }
        match self.account_status(&account, model, now_ms) {
            CandidateStatus::Timed(retry_at_ms) => StartAvailability::TimedQuota { retry_at_ms },
            CandidateStatus::Ready | CandidateStatus::Unknown => StartAvailability::NotDeferred,
        }
    }

    fn continuing_availability(
        &self,
        account_id: &str,
        provider_id: &str,
        model: &str,
        now_ms: i64,
    ) -> StartAvailability {
        let Ok(Some(account)) = self.store.get_account(account_id) else {
            return StartAvailability::NotDeferred;
        };
        if account.provider_id != provider_id || account.state != AccountState::Active {
            return StartAvailability::NotDeferred;
        }
        match self.account_status(&account, model, now_ms) {
            CandidateStatus::Timed(retry_at_ms) => {
                if self.switches_to_another(provider_id, model, account_id, now_ms) {
                    StartAvailability::NotDeferred
                } else {
                    StartAvailability::TimedQuota { retry_at_ms }
                }
            }
            CandidateStatus::Ready | CandidateStatus::Unknown => StartAvailability::NotDeferred,
        }
    }

    fn switches_to_another(
        &self,
        provider_id: &str,
        model: &str,
        account_id: &str,
        now_ms: i64,
    ) -> bool {
        self.has_other_eligible_account(provider_id, model, account_id, now_ms)
            .unwrap_or(false)
    }

    fn pool_availability(
        &self,
        provider_id: &str,
        model: &str,
        excluded: Option<&str>,
        now_ms: i64,
    ) -> StartAvailability {
        let Ok(accounts) = self.store.list_accounts(Some(provider_id)) else {
            return StartAvailability::NotDeferred;
        };
        let mut earliest: Option<i64> = None;
        for account in accounts {
            if account.state != AccountState::Active || excluded == Some(account.id.as_str()) {
                continue;
            }
            match self.blocking_status(&account, model, now_ms) {
                Some(CandidateStatus::Timed(retry_at_ms)) => {
                    earliest = Some(earliest.map_or(retry_at_ms, |held| held.min(retry_at_ms)));
                }
                _ => return StartAvailability::NotDeferred,
            }
        }
        match earliest {
            Some(retry_at_ms) => StartAvailability::TimedQuota { retry_at_ms },
            None => StartAvailability::NotDeferred,
        }
    }

    fn account_status(
        &self,
        account: &AccountRecord,
        model: &str,
        now_ms: i64,
    ) -> CandidateStatus {
        if let Some(status) = self.blocking_status(account, model, now_ms) {
            return status;
        }
        let Ok(state) = self.state.read() else {
            return CandidateStatus::Unknown;
        };
        let rank = compute_rank(
            state.readings.get(&account.id),
            model,
            now_ms / 1000,
            RoutingPolicy::failover(),
        );
        match rank.health {
            QuotaHealth::Spent => match rank.recovers_at {
                Some(until) => CandidateStatus::Timed(until.saturating_mul(1000)),
                None => CandidateStatus::Unknown,
            },
            QuotaHealth::Clear | QuotaHealth::Gated => CandidateStatus::Ready,
        }
    }

    fn blocking_status(
        &self,
        account: &AccountRecord,
        model: &str,
        now_ms: i64,
    ) -> Option<CandidateStatus> {
        let Ok(state) = self.state.read() else {
            return Some(CandidateStatus::Unknown);
        };
        let now_secs = now_ms / 1000;
        let mut deadline_ms: Option<i64> = None;
        if let Some(remaining) = active_cooldown_remaining_ms(&state, &account.id, model, now_ms) {
            deadline_ms = Some(now_ms.saturating_add(remaining));
        }
        if let Some(until) = active_persisted_limit(&self.store, &account.id, model, now_secs) {
            deadline_ms = Some(deadline_ms.unwrap_or(0).max(until.saturating_mul(1000)));
        }
        let mut undated = false;
        if let Some(reading) = state
            .readings
            .get(&account.id)
            .filter(|reading| reading_is_fresh(reading, now_secs))
        {
            undated = reading.balance == BalanceState::Empty;
            for window in &reading.windows {
                if window.used_percent < 100.0 || !quota_window_applies(window, model) {
                    continue;
                }
                match window.reset_at {
                    Some(reset_at) if reset_at <= now_secs => {}
                    Some(reset_at) => {
                        deadline_ms = Some(
                            deadline_ms
                                .unwrap_or(0)
                                .max(reset_at.saturating_mul(1000)),
                        );
                    }
                    None => undated = true,
                }
            }
        }
        if undated {
            return Some(CandidateStatus::Unknown);
        }
        deadline_ms.map(CandidateStatus::Timed)
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
