use std::collections::HashSet;

use dyna_accounts_contracts::{
    AccountState, AcquireAccountReq, AcquireAccountRes, QuotaReading, StartAvailability,
    StartAvailabilityRequest,
};
use nacho_kernel::Context;

use super::continuing::{ContinuingAccountStatus, duration_to_u64_ms, unavailable_from_error};
use super::rank::{QuotaHealth, RoutingPolicy, compute_rank, quota_window_applies};
use super::{
    QuotaError, QuotaRouter, QuotaState, RouteRequest, active_cooldown_remaining_ms,
    active_persisted_limit, fresh_reading_spend,
};
use crate::store::{AccountRecord, StoreError};

pub(super) enum RecoveryRoutes {
    None,
    Exact(String),
    CoolingOwner { until_ms: i64, legacy: bool },
    Switchable,
    Pool,
}

pub(super) struct Decision {
    response: AcquireAccountRes,
    recovery: RecoveryRoutes,
}

impl Decision {
    pub(super) fn new(response: AcquireAccountRes, recovery: RecoveryRoutes) -> Self {
        Self { response, recovery }
    }
}

impl QuotaRouter {
    pub fn start_availability(
        &self,
        req: &StartAvailabilityRequest,
        handoff: bool,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let acquire = AcquireAccountReq {
            provider_id: req.provider_id.clone(),
            model: req.model.clone(),
            session_id: Some(req.session_id.clone()).filter(|s| !s.is_empty()),
            previous_account_id: req.previous_account_id.clone(),
            requested_account_id: req.requested_account_id.clone(),
            continuing: req.continuing,
            tried: req.excluded_account_id.iter().cloned().collect(),
        };
        if !handoff && let Some(pin) = acquire.requested_account_id.as_deref() {
            let snapshot = self.routing_snapshot(&req.provider_id, &req.model, now_ms / 1000)?;
            if snapshot
                .iter()
                .any(|account| account.account_id == pin && account.rank.is_some())
            {
                return Ok(StartAvailability::Usable);
            }
            return self.wait(&acquire, RecoveryRoutes::Exact(pin.to_owned()), now_ms);
        }
        let decision = self.acquire_decision(&acquire, handoff, now_ms)?;
        match decision.response {
            AcquireAccountRes::Use { .. } | AcquireAccountRes::Switch { .. } => {
                Ok(StartAvailability::Usable)
            }
            _ => self.wait(&acquire, decision.recovery, now_ms),
        }
    }

    pub async fn acquire_account(
        &self,
        ctx: Option<&Context>,
        req: AcquireAccountReq,
        now_ms: i64,
        handoff: bool,
    ) -> Result<AcquireAccountRes, QuotaError> {
        let decision = self.acquire_decision(&req, handoff, now_ms)?;
        if !handoff
            && let AcquireAccountRes::Switch { from_account_id } = &decision.response
            && let Some(session_id) = req.session_id.as_deref()
        {
            self.emit_switch(ctx, session_id, &req.provider_id, (from_account_id, None))
                .await;
        }
        Ok(decision.response)
    }

    fn acquire_decision(
        &self,
        req: &AcquireAccountReq,
        handoff: bool,
        now_ms: i64,
    ) -> Result<Decision, QuotaError> {
        let session_id = req.session_id.as_deref().filter(|s| !s.is_empty());
        if handoff {
            if let Some(decision) = self.acquire_quota_handoff(req, session_id, now_ms)? {
                return Ok(decision);
            }
        } else if req.continuing
            && req.tried.is_empty()
            && let Some(sid) = session_id
            && let Some(affinity) = self.store.get_session_affinity(sid, &req.provider_id)?
        {
            if self.soft_pin_requests_switch(req, sid, &affinity, now_ms)? {
                return Ok(switch(affinity));
            }
            return self.owner_decision(req, &affinity, OwnerRoute::Legacy, now_ms);
        }
        let route = RouteRequest {
            provider_id: req.provider_id.clone(),
            model: req.model.clone(),
            session_id: req.session_id.clone(),
        };
        let tried: HashSet<_> = req.tried.iter().cloned().collect();
        let res = match self.select_account_ms(&route, &tried, now_ms) {
            Ok(selected) => AcquireAccountRes::Use {
                account_id: selected.account.id,
            },
            Err(QuotaError::Cooldown { retry_after }) => AcquireAccountRes::Cooldown {
                retry_after_ms: duration_to_u64_ms(retry_after),
            },
            Err(error @ (QuotaError::Store(_) | QuotaError::LockPoisoned)) => return Err(error),
            Err(error) => unavailable_from_error(error),
        };
        Ok(Decision::new(res, RecoveryRoutes::Pool))
    }

    pub(super) fn owner_decision(
        &self,
        req: &AcquireAccountReq,
        account: &str,
        route: OwnerRoute,
        now_ms: i64,
    ) -> Result<Decision, QuotaError> {
        let status =
            self.continuing_account_status(&req.provider_id, &req.model, account, now_ms)?;
        let mut recovery = RecoveryRoutes::Exact(account.to_owned());
        let response = match status {
            ContinuingAccountStatus::Ready(acc) => AcquireAccountRes::Use { account_id: acc.id },
            ContinuingAccountStatus::Cooldown { retry_after } => {
                if route != OwnerRoute::Pin {
                    recovery = RecoveryRoutes::CoolingOwner {
                        until_ms: now_ms.saturating_add(super::duration_to_i64_ms(retry_after)),
                        legacy: route == OwnerRoute::Legacy,
                    };
                }
                AcquireAccountRes::Cooldown {
                    retry_after_ms: duration_to_u64_ms(retry_after),
                }
            }
            ContinuingAccountStatus::Unusable(error) if route == OwnerRoute::Pin => {
                return Ok(pin_unavailable(&error.to_string(), recovery));
            }
            ContinuingAccountStatus::Unusable(error) => {
                if route == OwnerRoute::Legacy || matches!(error, QuotaError::AllSpent { .. }) {
                    if self.has_other_eligible_account(
                        &req.provider_id,
                        &req.model,
                        account,
                        now_ms,
                    )? {
                        return Ok(switch(account.to_owned()));
                    }
                    recovery = RecoveryRoutes::Switchable;
                }
                unavailable_from_error(error)
            }
        };
        Ok(Decision::new(response, recovery))
    }

    fn wait(
        &self,
        req: &AcquireAccountReq,
        routes: RecoveryRoutes,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let require_rank = !matches!(routes, RecoveryRoutes::Pool);
        let (floor, pin_session) = match routes {
            RecoveryRoutes::CoolingOwner { until_ms, legacy } => {
                (until_ms, req.session_id.as_deref().filter(|_| legacy))
            }
            _ => (now_ms, None),
        };
        let accounts: Vec<_> = match routes {
            RecoveryRoutes::None => return Ok(StartAvailability::Wait { retry_at_ms: None }),
            RecoveryRoutes::Exact(pin) => self.store.get_account(&pin)?.into_iter().collect(),
            _ => self
                .store
                .list_accounts(Some(&req.provider_id))?
                .into_iter()
                .filter(|a| !req.tried.contains(&a.id))
                .collect(),
        };
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let legacy_pin = pin_session.and_then(|sid| {
            state
                .soft_pins
                .get(&(sid.to_owned(), req.provider_id.clone()))
        });
        let mut earliest = None;
        for account in accounts
            .iter()
            .filter(|a| a.provider_id == req.provider_id && a.state == AccountState::Active)
        {
            let Some(ready) =
                self.recovery_ms(&state, account, &req.model, (now_ms, require_rank))?
            else {
                continue;
            };
            // Ordinary switches wait for the owner's cooldown. Once it ends, either
            // the owner can resume or its remaining spend permits failover.
            let ordinary = ready.max(floor);
            // Only a legacy soft-pin switch can preempt that cooldown, and only
            // under the stricter pin gates, not merely failover eligibility.
            let at = if ready < floor && legacy_pin == Some(&account.id) {
                soft_pin_opening(state.readings.get(&account.id), &req.model, ready, floor)
                    .unwrap_or(ordinary)
            } else {
                ordinary
            };
            if at > now_ms {
                earliest = Some(earliest.map_or(at, |other: i64| other.min(at)));
            }
        }
        Ok(StartAvailability::Wait {
            retry_at_ms: earliest,
        })
    }

    fn recovery_ms(
        &self,
        state: &QuotaState,
        account: &AccountRecord,
        model: &str,
        (now_ms, require_rank): (i64, bool),
    ) -> Result<Option<i64>, StoreError> {
        let now = now_ms / 1000;
        let reading = state.readings.get(&account.id);
        let fresh = reading.and_then(|reading| fresh_reading_spend(reading, model, now));
        let ranked =
            require_rank.then(|| compute_rank(reading, model, now, RoutingPolicy::failover()));
        if fresh == Some(None) || ranked.as_ref().is_some_and(|rank| rank.undated_spend) {
            return Ok(None);
        }
        let limit = active_persisted_limit(&self.store, &account.id, model, now)?;
        let quota_ms = [
            limit,
            fresh.flatten(),
            ranked.and_then(|rank| rank.recovers_at),
        ]
        .into_iter()
        .flatten()
        .max()
        .map(|s| s.saturating_mul(1000));
        let cooldown_ms = active_cooldown_remaining_ms(state, &account.id, model, now_ms)
            .map(|ms| now_ms.saturating_add(ms));
        Ok(Some(quota_ms.max(cooldown_ms).unwrap_or(now_ms)))
    }
}

// A pin may already satisfy the preference gates when its hard constraints
// expire, or become clear at a window reset or the long reserve horizon.
fn soft_pin_opening(
    reading: Option<&QuotaReading>,
    model: &str,
    ready: i64,
    before: i64,
) -> Option<i64> {
    let policy = RoutingPolicy::gates();
    let clear =
        |at: i64| compute_rank(reading, model, at / 1000, policy).health == QuotaHealth::Clear;
    if clear(ready) {
        return Some(ready);
    }
    let reading = reading?;
    reading
        .windows
        .iter()
        .filter(|w| quota_window_applies(w, model))
        .filter_map(|w| w.reset_at)
        .flat_map(|at| [at, at.saturating_sub(policy.reserve_horizon_secs)])
        .chain([
            reading
                .observed_at
                .saturating_add(super::REFRESH_INTERVAL_SECS),
            reading
                .observed_at
                .saturating_add(super::MAX_READING_AGE_SECS),
        ])
        .map(|s| s.saturating_mul(1000))
        .filter(|&at| ready < at && at < before && clear(at))
        .min()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnerRoute {
    Pin,
    Legacy,
    Handoff,
}

fn switch(from_account_id: String) -> Decision {
    Decision::new(
        AcquireAccountRes::Switch { from_account_id },
        RecoveryRoutes::None,
    )
}

pub(super) fn pin_unavailable(reason: &str, recovery: RecoveryRoutes) -> Decision {
    Decision::new(
        AcquireAccountRes::Unavailable {
            code: "account_pin_unavailable".to_owned(),
            message: format!(
                "The pinned account is not available: {reason}. Check Settings > Accounts."
            ),
            retry_after_ms: None,
        },
        recovery,
    )
}
