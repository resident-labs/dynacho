use dyna_accounts_contracts::{AcquireAccountReq, StartAvailability, StartAvailabilityRequest};

use super::recheck::account_recheck;
use super::{QuotaError, QuotaRouter, Recheck};

impl QuotaRouter {
    pub fn start_availability(
        &self,
        req: &StartAvailabilityRequest,
        quota_handoff: bool,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let requested = non_empty(req.requested_account_id.as_deref());
        // A non-handoff pin never reaches acquire: Rooms checks the pin against the
        // routing snapshot, so answer it from that gate and the account's own evidence.
        if !quota_handoff && let Some(pin) = requested {
            return self.pinned_gate_availability(&req.provider_id, &req.model, pin, now_ms);
        }
        let excluded = non_empty(req.excluded_account_id.as_deref());
        let acquire = AcquireAccountReq {
            provider_id: req.provider_id.clone(),
            model: req.model.clone(),
            session_id: non_empty(Some(&req.session_id)).map(str::to_owned),
            previous_account_id: non_empty(req.previous_account_id.as_deref()).map(str::to_owned),
            requested_account_id: requested.map(str::to_owned),
            continuing: req.continuing && excluded.is_none(),
            tried: excluded
                .map(|account_id| vec![account_id.to_owned()])
                .unwrap_or_default(),
        };
        let decision = self.acquire_decision(&acquire, now_ms, quota_handoff)?;
        Ok(availability(decision.recheck))
    }

    fn pinned_gate_availability(
        &self,
        provider_id: &str,
        model: &str,
        account_id: &str,
        now_ms: i64,
    ) -> Result<StartAvailability, QuotaError> {
        let views = self.routing_snapshot(provider_id, model, now_ms / 1000)?;
        if views
            .iter()
            .any(|view| view.account_id == account_id && view.rank.is_some())
        {
            return Ok(StartAvailability::NotDeferred);
        }
        let recheck = account_recheck(self, provider_id, model, account_id, now_ms);
        Ok(availability(recheck))
    }
}

fn availability(recheck: Recheck) -> StartAvailability {
    match recheck {
        Recheck::Deferred(retry_at_ms) => StartAvailability::TimedQuota { retry_at_ms },
        Recheck::NotDeferred => StartAvailability::NotDeferred,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}
