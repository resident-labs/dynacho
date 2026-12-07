use std::collections::HashSet;

use dyna_accounts_contracts::{
    AccountOutcome, AcquireAccountReq, AcquireAccountRes, ReportOutcomeReq,
};
use nacho_kernel::Context;

use super::continuing::{
    ContinuingAccountStatus, duration_to_u64_ms, publish_switch, unavailable_from_error,
};
use super::recheck::{account_recheck, duration_ms};
use super::{AcquireDecision, QuotaError, QuotaRouter, Recheck, account_pauses_session};

struct HandoffStatus<'a> {
    req: &'a AcquireAccountReq,
    pinned: bool,
    account: &'a str,
    now_ms: i64,
}

pub(super) struct Handoff<'a> {
    pub req: &'a AcquireAccountReq,
    pub session_id: Option<&'a str>,
    pub tried: &'a HashSet<String>,
    pub continuing: bool,
    pub now_ms: i64,
}

impl QuotaRouter {
    pub(super) fn quota_handoff_decision(
        &self,
        handoff: Handoff<'_>,
    ) -> Result<Option<AcquireDecision>, QuotaError> {
        let Handoff {
            req,
            session_id,
            tried,
            continuing,
            now_ms,
        } = handoff;
        let affinity = session_id
            .map(|sid| self.store.get_session_affinity(sid, &req.provider_id))
            .transpose()?
            .flatten();
        let owner = req.previous_account_id.as_deref().or(affinity.as_deref());
        if let Some(owner) = owner
            && let Some(decision) = self.paused_owner(owner, &req.provider_id)?
        {
            return Ok(Some(decision));
        }
        let requested = req.requested_account_id.as_deref();
        if let Some(pin) = requested.filter(|pin| tried.contains(*pin)) {
            return Ok(Some(self.excluded_pin_decision(req, pin, now_ms)));
        }
        let pin = session_id
            .map(|sid| self.get_soft_pin(sid, &req.provider_id))
            .transpose()?
            .flatten()
            .filter(|pin| !tried.contains(pin));
        let exact = pin.as_deref().or(requested);
        let Some(account) = exact.or(owner.filter(|_| continuing)) else {
            return Ok(None);
        };
        let status =
            self.continuing_account_status(&req.provider_id, &req.model, account, now_ms)?;
        let branch = HandoffStatus {
            req,
            pinned: exact.is_some(),
            account,
            now_ms,
        };
        Ok(Some(self.handoff_status_decision(branch, status)?))
    }

    fn excluded_pin_decision(
        &self,
        req: &AcquireAccountReq,
        account_id: &str,
        now_ms: i64,
    ) -> AcquireDecision {
        let recheck = account_recheck(self, &req.provider_id, &req.model, account_id, now_ms);
        AcquireDecision::new(AcquireAccountRes::Unavailable {
            code: "account_pin_unavailable".to_owned(),
            message: "The pinned account is not available: this start excludes it. Check Settings > Accounts."
                .to_owned(),
            retry_after_ms: None,
        })
        .recheck(recheck)
    }

    fn handoff_status_decision(
        &self,
        branch: HandoffStatus<'_>,
        status: ContinuingAccountStatus,
    ) -> Result<AcquireDecision, QuotaError> {
        let HandoffStatus {
            req,
            pinned,
            account,
            now_ms,
        } = branch;
        Ok(match status {
            ContinuingAccountStatus::Ready(acc) => {
                AcquireDecision::new(AcquireAccountRes::Use { account_id: acc.id })
            }
            ContinuingAccountStatus::Cooldown { retry_after } => {
                AcquireDecision::new(AcquireAccountRes::Cooldown {
                    retry_after_ms: duration_to_u64_ms(retry_after),
                })
                .recheck(Recheck::Deferred(
                    now_ms.saturating_add(duration_ms(retry_after)),
                ))
            }
            ContinuingAccountStatus::Unusable(QuotaError::AllSpent { .. })
                if !pinned
                    && self.has_other_eligible_account(
                        &req.provider_id,
                        &req.model,
                        account,
                        now_ms,
                    )? =>
            {
                AcquireDecision::new(AcquireAccountRes::Switch {
                    from_account_id: account.to_owned(),
                })
            }
            ContinuingAccountStatus::Unusable(error) if pinned => {
                let recheck =
                    account_recheck(self, &req.provider_id, &req.model, account, now_ms);
                AcquireDecision::new(AcquireAccountRes::Unavailable {
                    code: "account_pin_unavailable".to_owned(),
                    message: format!(
                        "The pinned account is not available: {error}. Check Settings > Accounts."
                    ),
                    retry_after_ms: None,
                })
                .recheck(recheck)
            }
            ContinuingAccountStatus::Unusable(error) => {
                let recheck =
                    self.owner_recheck(&req.provider_id, &req.model, account, now_ms);
                AcquireDecision::new(unavailable_from_error(error)).recheck(recheck)
            }
        })
    }

    fn paused_owner(
        &self,
        owner: &str,
        provider_id: &str,
    ) -> Result<Option<AcquireDecision>, QuotaError> {
        if let Some(account) = self.store.get_account(owner)?
            && account_pauses_session(&account, provider_id)
        {
            return Ok(Some(AcquireDecision::new(AcquireAccountRes::Unavailable {
                code: "account_paused".to_owned(),
                message: format!(
                    "The session's account is paused: {}. Check Settings > Accounts.",
                    account.reason.as_deref().unwrap_or("account unavailable")
                ),
                retry_after_ms: None,
            })));
        }
        Ok(None)
    }

    pub(super) async fn report_quota_handoff(
        &self,
        ctx: Option<&Context>,
        req: &ReportOutcomeReq,
        now_ms: i64,
    ) -> Result<(), QuotaError> {
        let Some(session_id) = req.session_id.as_deref().filter(|sid| !sid.is_empty()) else {
            return Ok(());
        };
        let quota = matches!(req.outcome, AccountOutcome::QuotaRefusal { .. });
        if quota || matches!(req.outcome, AccountOutcome::Quarantine { .. }) {
            self.store
                .set_session_affinity(session_id, &req.provider_id, &req.account_id, now_ms / 1000)
                .await?;
        }
        if quota
            && req.loop_turn_id.is_some()
            && self.get_soft_pin(session_id, &req.provider_id)?.is_none()
            && self.has_other_eligible_account(
                &req.provider_id,
                &req.model,
                &req.account_id,
                now_ms,
            )?
        {
            publish_switch(
                ctx,
                session_id,
                &req.provider_id,
                (&req.account_id, req.loop_turn_id),
            )
            .await;
        }
        Ok(())
    }
}
