use dyna_accounts_contracts::{
    AccountState, BalanceState, StartAvailability, StartAvailabilityRequest,
};

use super::rank::{
    QuotaHealth, RoutingPolicy, compute_rank, quota_window_applies, reading_is_fresh,
};
use super::{
    QuotaError, QuotaRouter, account_pauses_session, active_cooldown_remaining_ms,
    persisted_limit_until,
};
use crate::store::AccountRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateStatus {
    Ready,
    Cooling(i64),
    Spent {
        retry_at_ms: i64,
        cooling_until_ms: Option<i64>,
    },
    Unknown,
}

impl QuotaRouter {
    pub fn start_availability(
        &self,
        req: &StartAvailabilityRequest,
        quota_handoff: bool,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let Some(provider_id) = non_empty(Some(&req.provider_id)) else {
            return Ok(StartAvailability::NotDeferred);
        };
        let session_id = non_empty(Some(&req.session_id));
        let affinity = self.session_affinity(session_id, provider_id)?;
        let owner = non_empty(req.previous_account_id.as_deref())
            .map(str::to_owned)
            .or(affinity);
        if let Some(owner) = owner.as_deref()
            && let Some(account) = self.store.get_account(owner)?
            && account_pauses_session(&account, provider_id)
        {
            return Ok(StartAvailability::NotDeferred);
        }
        let requested = non_empty(req.requested_account_id.as_deref()).map(str::to_owned);
        let exact = if quota_handoff {
            self.soft_pin(session_id, provider_id)?.or(requested)
        } else {
            requested
        };
        if let Some(exact) = exact.as_deref() {
            return self.single_account_availability(exact, provider_id, &req.model, now_ms);
        }
        let excluded = non_empty(req.excluded_account_id.as_deref());
        if excluded.is_none() && req.continuing {
            let continuing = if quota_handoff {
                owner
            } else {
                self.session_affinity(session_id, provider_id)?
            };
            if let Some(continuing) = continuing.as_deref() {
                return self.continuing_availability(continuing, provider_id, &req.model, now_ms);
            }
        }
        self.pool_availability(provider_id, &req.model, excluded, now_ms)
    }

    fn soft_pin(
        &self,
        session_id: Option<&str>,
        provider_id: &str,
    ) -> Result<Option<String>, QuotaError> {
        Ok(session_id
            .map(|sid| self.get_soft_pin(sid, provider_id))
            .transpose()?
            .flatten())
    }

    fn session_affinity(
        &self,
        session_id: Option<&str>,
        provider_id: &str,
    ) -> Result<Option<String>, QuotaError> {
        Ok(session_id
            .map(|sid| self.store.get_session_affinity(sid, provider_id))
            .transpose()?
            .flatten())
    }

    fn single_account_availability(
        &self,
        account_id: &str,
        provider_id: &str,
        model: &str,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let Some(account) = self.store.get_account(account_id)? else {
            return Ok(StartAvailability::NotDeferred);
        };
        if account.provider_id != provider_id || account.state != AccountState::Active {
            return Ok(StartAvailability::NotDeferred);
        }
        Ok(match self.account_status(&account, model, now_ms)? {
            CandidateStatus::Cooling(retry_at_ms)
            | CandidateStatus::Spent { retry_at_ms, .. } => {
                StartAvailability::TimedQuota { retry_at_ms }
            }
            CandidateStatus::Unknown | CandidateStatus::Ready => StartAvailability::NotDeferred,
        })
    }

    fn continuing_availability(
        &self,
        account_id: &str,
        provider_id: &str,
        model: &str,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let Some(account) = self.store.get_account(account_id)? else {
            return Ok(StartAvailability::NotDeferred);
        };
        if account.provider_id != provider_id || account.state != AccountState::Active {
            return Ok(StartAvailability::NotDeferred);
        }
        match self.account_status(&account, model, now_ms)? {
            CandidateStatus::Ready => Ok(StartAvailability::NotDeferred),
            CandidateStatus::Cooling(retry_at_ms) => {
                Ok(StartAvailability::TimedQuota { retry_at_ms })
            }
            CandidateStatus::Unknown => {
                if self.has_other_eligible_account(provider_id, model, account_id, now_ms)? {
                    return Ok(StartAvailability::NotDeferred);
                }
                Ok(match self.earliest_alternative_ms(provider_id, model, account_id, now_ms)? {
                    Some(retry_at_ms) => StartAvailability::TimedQuota { retry_at_ms },
                    None => StartAvailability::NotDeferred,
                })
            }
            CandidateStatus::Spent {
                retry_at_ms: owner_ms,
                cooling_until_ms,
            } => {
                if self.has_other_eligible_account(provider_id, model, account_id, now_ms)? {
                    return Ok(StartAvailability::NotDeferred);
                }
                let cooling_until = cooling_until_ms.unwrap_or(0);
                let alternative =
                    self.earliest_alternative_ms(provider_id, model, account_id, now_ms)?
                        .map(|ms| ms.max(cooling_until));
                Ok(StartAvailability::TimedQuota {
                    retry_at_ms: alternative.map_or(owner_ms, |ms| ms.min(owner_ms)),
                })
            }
        }
    }

    fn earliest_alternative_ms(
        &self,
        provider_id: &str,
        model: &str,
        owner_id: &str,
        now_ms: i64,
    ) -> Result<Option<i64>, QuotaError> {
        let accounts = self.store.list_accounts(Some(provider_id))?;
        let mut earliest: Option<i64> = None;
        for account in accounts {
            if account.id == owner_id || account.state != AccountState::Active {
                continue;
            }
            let deadline = match self.blocking_status(&account, model, now_ms)? {
                Some(CandidateStatus::Cooling(ms))
                | Some(CandidateStatus::Spent { retry_at_ms: ms, .. }) => Some(ms),
                Some(CandidateStatus::Ready) | Some(CandidateStatus::Unknown) | None => None,
            };
            if let Some(ms) = deadline {
                earliest = Some(earliest.map_or(ms, |held| held.min(ms)));
            }
        }
        Ok(earliest)
    }

    fn pool_availability(
        &self,
        provider_id: &str,
        model: &str,
        excluded: Option<&str>,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let accounts = self.store.list_accounts(Some(provider_id))?;
        let mut earliest: Option<i64> = None;
        for account in accounts {
            if account.state != AccountState::Active || excluded == Some(account.id.as_str()) {
                continue;
            }
            match self.blocking_status(&account, model, now_ms)? {
                Some(CandidateStatus::Cooling(retry_at_ms))
                | Some(CandidateStatus::Spent { retry_at_ms, .. }) => {
                    earliest = Some(earliest.map_or(retry_at_ms, |held| held.min(retry_at_ms)));
                }
                Some(CandidateStatus::Ready) | Some(CandidateStatus::Unknown) | None => {
                    return Ok(StartAvailability::NotDeferred);
                }
            }
        }
        Ok(match earliest {
            Some(retry_at_ms) => StartAvailability::TimedQuota { retry_at_ms },
            None => StartAvailability::NotDeferred,
        })
    }

    fn account_status(
        &self,
        account: &AccountRecord,
        model: &str,
        now_ms: i64,
    ) -> Result<CandidateStatus, QuotaError> {
        if let Some(status) = self.blocking_status(account, model, now_ms)? {
            return Ok(status);
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let rank = compute_rank(
            state.readings.get(&account.id),
            model,
            now_ms / 1000,
            RoutingPolicy::failover(),
        );
        Ok(match rank.health {
            QuotaHealth::Spent => match rank.recovers_at {
                Some(until) => CandidateStatus::Spent {
                    retry_at_ms: until.saturating_mul(1000),
                    cooling_until_ms: None,
                },
                None => CandidateStatus::Unknown,
            },
            QuotaHealth::Clear | QuotaHealth::Gated => CandidateStatus::Ready,
        })
    }

    fn blocking_status(
        &self,
        account: &AccountRecord,
        model: &str,
        now_ms: i64,
    ) -> Result<Option<CandidateStatus>, QuotaError> {
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let now_secs = now_ms / 1000;
        let cooling_ms = active_cooldown_remaining_ms(&state, &account.id, model, now_ms)
            .map(|remaining| now_ms.saturating_add(remaining));
        let mut spent_ms = persisted_limit_until(&self.store, &account.id, model, now_secs)?
            .map(|until| until.saturating_mul(1000));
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
                        let ms = reset_at.saturating_mul(1000);
                        spent_ms = Some(spent_ms.map_or(ms, |held| held.max(ms)));
                    }
                    None => undated = true,
                }
            }
        }
        if undated {
            return Ok(Some(CandidateStatus::Unknown));
        }
        Ok(match (cooling_ms, spent_ms) {
            (Some(cooling), None) => Some(CandidateStatus::Cooling(cooling)),
            (Some(cooling), Some(spent)) => Some(CandidateStatus::Spent {
                retry_at_ms: cooling.max(spent),
                cooling_until_ms: Some(cooling),
            }),
            (None, Some(spent)) => Some(CandidateStatus::Spent {
                retry_at_ms: spent,
                cooling_until_ms: None,
            }),
            (None, None) => None,
        })
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
