use std::collections::HashSet;
use std::time::Duration;

use dyna_accounts_contracts::{
    AccountOutcome, AccountState, AccountSwitchEvent, AcquireAccountReq, AcquireAccountRes,
    ReportOutcomeReq, ReportOutcomeRes, TOPIC_ACCOUNT_SWITCH, is_active_for_provider,
};
use nacho_contracts::topics;
use nacho_kernel::{Context, Payload};
use serde_json::json;

use super::rank::{QuotaHealth, RoutingPolicy, compute_rank};
use super::recheck::{
    PoolEvidence, account_evidence, alternative_deadline, duration_ms,
    pool_evidence as pool_evidence_for, recheck_from,
};
use super::{
    AcquireDecision, QuotaError, QuotaRouter, QuotaState, Recheck, RouteRequest, SwitchEffect,
    active_cooldown_remaining_ms, freshly_spent,
};
use crate::PLUGIN_ID;
use crate::store::{AccountRecord, AccountStore};

#[derive(Debug, Clone)]
pub enum ContinuingAccountStatus {
    Ready(AccountRecord),
    Cooldown { retry_after: Duration },
    Unusable(QuotaError),
}

impl QuotaRouter {
    pub fn continuing_account_status(
        &self,
        provider_id: &str,
        model: &str,
        account_id: &str,
        now_ms: i64,
    ) -> Result<ContinuingAccountStatus, QuotaError> {
        let Some(acc) = self.store.get_account(account_id)? else {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                provider_id.to_owned(),
            )));
        };
        if !is_active_for_provider(&acc.provider_id, acc.state, provider_id) {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::NoAccounts(
                provider_id.to_owned(),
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
        if let Some(recovery) = freshly_spent(&self.store, &state, &acc, model, now_secs) {
            return Ok(ContinuingAccountStatus::Unusable(QuotaError::AllSpent {
                retry_after: recovery_retry_after(recovery, now_secs),
            }));
        }
        let rank = compute_rank(
            state.readings.get(&acc.id),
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

    pub fn has_other_eligible_account(
        &self,
        provider_id: &str,
        model: &str,
        exclude_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let accounts = self.store.list_accounts(Some(provider_id))?;
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let check = EligibilityCheck {
            model,
            now_ms,
            policy: RoutingPolicy::failover(),
        };
        Ok(accounts
            .iter()
            .any(|acc| acc.id != exclude_id && is_eligible_candidate(&self.store, &state, acc, &check)))
    }

    pub fn is_soft_pin_eligible(
        &self,
        provider_id: &str,
        model: &str,
        pin_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let Some(acc) = self.store.get_account(pin_id)? else {
            return Ok(false);
        };
        if acc.provider_id != provider_id {
            return Ok(false);
        }
        let state = self.state.read().map_err(|_| QuotaError::LockPoisoned)?;
        let check = EligibilityCheck {
            model,
            now_ms,
            policy: RoutingPolicy::gates(),
        };
        Ok(is_eligible_candidate(&self.store, &state, &acc, &check))
    }

    pub async fn acquire_account(
        &self,
        ctx: Option<&Context>,
        req: AcquireAccountReq,
        now_ms: i64,
        quota_handoff: bool,
    ) -> Result<AcquireAccountRes, QuotaError> {
        let decision = self.acquire_decision(&req, now_ms, quota_handoff)?;
        if let Some(effect) = decision.effect {
            self.apply_switch(ctx, effect).await;
        }
        Ok(decision.res)
    }

    pub(crate) fn acquire_decision(
        &self,
        req: &AcquireAccountReq,
        now_ms: i64,
        quota_handoff: bool,
    ) -> Result<AcquireDecision, QuotaError> {
        let session_id = req.session_id.as_deref().filter(|s| !s.is_empty());
        let tried: HashSet<String> = req.tried.iter().cloned().collect();
        let continuing = req.continuing && !self.excludes_owner(req, session_id, &tried)?;
        if quota_handoff {
            if let Some(decision) =
                self.quota_handoff_decision(req, session_id, continuing, now_ms)?
            {
                return Ok(decision);
            }
        } else if continuing
            && let Some(session_id) = session_id
            && let Some(aff_id) = self
                .store
                .get_session_affinity(session_id, &req.provider_id)?
        {
            return self.continuing_decision(req, session_id, &aff_id, now_ms);
        }
        let route = RouteRequest {
            provider_id: req.provider_id.clone(),
            model: req.model.clone(),
            session_id: req.session_id.clone(),
        };
        self.pool_decision(&route, &tried, now_ms)
    }

    fn excludes_owner(
        &self,
        req: &AcquireAccountReq,
        session_id: Option<&str>,
        tried: &HashSet<String>,
    ) -> Result<bool, QuotaError> {
        if tried.is_empty() {
            return Ok(false);
        }
        let affinity = match session_id {
            Some(session_id) => self.store.get_session_affinity(session_id, &req.provider_id)?,
            None => None,
        };
        let owner = req.previous_account_id.as_deref().or(affinity.as_deref());
        Ok(owner.is_some_and(|owner| tried.contains(owner)))
    }

    fn pool_decision(
        &self,
        route: &RouteRequest,
        tried: &HashSet<String>,
        now_ms: i64,
    ) -> Result<AcquireDecision, QuotaError> {
        match self.select_account_ms(route, tried, now_ms) {
            Ok(sel) => Ok(AcquireDecision::new(AcquireAccountRes::Use {
                account_id: sel.account.id,
            })),
            Err(QuotaError::Cooldown { retry_after }) => {
                Ok(AcquireDecision::new(AcquireAccountRes::Cooldown {
                    retry_after_ms: duration_to_u64_ms(retry_after),
                })
                .recheck(self.pool_recheck(route, tried, now_ms)))
            }
            Err(err @ QuotaError::AllSpent { .. }) => Ok(
                AcquireDecision::new(unavailable_from_error(err))
                    .recheck(self.pool_recheck(route, tried, now_ms)),
            ),
            Err(err) => Ok(AcquireDecision::new(unavailable_from_error(err))),
        }
    }

    fn pool_recheck(
        &self,
        route: &RouteRequest,
        tried: &HashSet<String>,
        now_ms: i64,
    ) -> Recheck {
        let evidence =
            pool_evidence_for(self, &route.provider_id, &route.model, tried, now_ms)
                .unwrap_or(PoolEvidence::None);
        recheck_from(evidence)
    }

    fn continuing_decision(
        &self,
        req: &AcquireAccountReq,
        session_id: &str,
        aff_id: &str,
        now_ms: i64,
    ) -> Result<AcquireDecision, QuotaError> {
        if self.soft_pin_requests_switch(req, session_id, aff_id, now_ms)? {
            return Ok(self.switch_decision(session_id, &req.provider_id, aff_id));
        }
        match self.continuing_account_status(&req.provider_id, &req.model, aff_id, now_ms)? {
            ContinuingAccountStatus::Ready(acc) => Ok(AcquireDecision::new(
                AcquireAccountRes::Use { account_id: acc.id },
            )),
            ContinuingAccountStatus::Cooldown { retry_after } => {
                Ok(AcquireDecision::new(AcquireAccountRes::Cooldown {
                    retry_after_ms: duration_to_u64_ms(retry_after),
                })
                .recheck(Recheck::Deferred(
                    now_ms.saturating_add(duration_ms(retry_after)),
                )))
            }
            ContinuingAccountStatus::Unusable(err) => {
                if self.has_other_eligible_account(&req.provider_id, &req.model, aff_id, now_ms)? {
                    Ok(self.switch_decision(session_id, &req.provider_id, aff_id))
                } else {
                    let recheck = self.owner_recheck(&req.provider_id, &req.model, aff_id, now_ms);
                    Ok(AcquireDecision::new(unavailable_from_error(err)).recheck(recheck))
                }
            }
        }
    }

    fn switch_decision(
        &self,
        session_id: &str,
        provider_id: &str,
        from_account_id: &str,
    ) -> AcquireDecision {
        AcquireDecision::new(AcquireAccountRes::Switch {
            from_account_id: from_account_id.to_owned(),
        })
        .switch(session_id, provider_id, None)
    }

    pub(super) fn owner_recheck(
        &self,
        provider_id: &str,
        model: &str,
        owner_id: &str,
        now_ms: i64,
    ) -> Recheck {
        let owner_ms = match account_evidence(self, provider_id, model, owner_id, now_ms) {
            Ok(Some(deadline)) => deadline,
            Ok(None) | Err(_) => return Recheck::NotDeferred,
        };
        match alternative_deadline(self, provider_id, model, owner_id, now_ms) {
            Ok(Some(alternative)) => Recheck::Deferred(owner_ms.min(alternative)),
            Ok(None) => Recheck::Deferred(owner_ms),
            Err(_) => Recheck::NotDeferred,
        }
    }

    async fn apply_switch(&self, ctx: Option<&Context>, effect: SwitchEffect) {
        self.emit_switch(
            ctx,
            &effect.session_id,
            &effect.provider_id,
            (&effect.from_account_id, effect.loop_turn_id),
        )
        .await;
    }

    pub async fn report_outcome(
        &self,
        ctx: Option<&Context>,
        req: ReportOutcomeReq,
        now_ms: i64,
        quota_handoff: bool,
    ) -> Result<ReportOutcomeRes, QuotaError> {
        let now_secs = now_ms / 1000;
        let Some(allow_switch) = self.apply_outcome(ctx, &req, now_ms, now_secs).await? else {
            return Ok(ReportOutcomeRes::Ok);
        };
        if quota_handoff {
            self.report_quota_handoff(ctx, &req, now_ms).await?;
            return Ok(ReportOutcomeRes::Ok);
        }
        self.maybe_switch_after_outcome(ctx, &req, allow_switch, now_ms)
            .await
    }

    async fn apply_outcome(
        &self,
        ctx: Option<&Context>,
        req: &ReportOutcomeReq,
        now_ms: i64,
        now_secs: i64,
    ) -> Result<Option<bool>, QuotaError> {
        match &req.outcome {
            AccountOutcome::Success => {
                if let Some(sid) = req.session_id.as_deref().filter(|s| !s.is_empty()) {
                    self.store
                        .set_session_affinity(sid, &req.provider_id, &req.account_id, now_secs)
                        .await?;
                }
                Ok(None)
            }
            AccountOutcome::QuotaRefusal {
                retry_after_secs,
                model_scoped,
            } => {
                let reset_at = retry_after_secs
                    .map(|s| now_secs.saturating_add(i64::try_from(s).unwrap_or(i64::MAX)));
                let scope = model_scoped.then_some(req.model.as_str());
                self.record_refusal(&req.account_id, scope, reset_at, now_secs)
                    .await?;
                emit_ui_updated(ctx, "account_limit_set").await;
                Ok(Some(true))
            }
            AccountOutcome::Cooldown {
                duration_ms,
                model_scoped,
            } => {
                let scope = model_scoped.then_some(req.model.as_str());
                let dur = Duration::from_millis(*duration_ms);
                self.record_cooldown(&req.account_id, scope, dur, now_ms)?;
                Ok(Some(false))
            }
            AccountOutcome::Quarantine {
                permanent,
                reason,
                allow_switch,
            } => {
                let state = if *permanent {
                    AccountState::Quarantined
                } else {
                    AccountState::SignInExpired
                };
                self.store
                    .set_account_state(&req.account_id, state, Some(reason.clone()), now_secs)
                    .await?;
                emit_ui_updated(ctx, "account_quarantined").await;
                Ok(Some(*allow_switch))
            }
            AccountOutcome::Unauthorized => Ok(Some(true)),
        }
    }

    async fn maybe_switch_after_outcome(
        &self,
        ctx: Option<&Context>,
        req: &ReportOutcomeReq,
        allow_switch: bool,
        now_ms: i64,
    ) -> Result<ReportOutcomeRes, QuotaError> {
        if !req.continuing || !allow_switch {
            return Ok(ReportOutcomeRes::Ok);
        }
        let Some(session_id) = req.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(ReportOutcomeRes::Ok);
        };
        if self.has_other_eligible_account(&req.provider_id, &req.model, &req.account_id, now_ms)? {
            self.emit_switch(
                ctx,
                session_id,
                &req.provider_id,
                (&req.account_id, req.loop_turn_id),
            )
            .await;
            return Ok(ReportOutcomeRes::Switch {
                from_account_id: req.account_id.clone(),
            });
        }
        Ok(ReportOutcomeRes::Ok)
    }

    fn soft_pin_requests_switch(
        &self,
        req: &AcquireAccountReq,
        session_id: &str,
        affinity_id: &str,
        now_ms: i64,
    ) -> Result<bool, QuotaError> {
        let Some(pin_id) = self.get_soft_pin(session_id, &req.provider_id)? else {
            return Ok(false);
        };
        if pin_id == affinity_id {
            return Ok(false);
        }
        self.is_soft_pin_eligible(&req.provider_id, &req.model, &pin_id, now_ms)
    }

    async fn emit_switch(
        &self,
        ctx: Option<&Context>,
        session_id: &str,
        provider_id: &str,
        (from_account_id, loop_turn_id): (&str, Option<u64>),
    ) {
        if self
            .get_soft_pin(session_id, provider_id)
            .ok()
            .flatten()
            .as_deref()
            == Some(from_account_id)
        {
            let _ = self.clear_soft_pin(session_id, provider_id);
        }
        publish_switch(
            ctx,
            session_id,
            provider_id,
            (from_account_id, loop_turn_id),
        )
        .await;
    }
}

pub(super) async fn publish_switch(
    ctx: Option<&Context>,
    session_id: &str,
    provider_id: &str,
    (from_account_id, loop_turn_id): (&str, Option<u64>),
) {
    if let Some(ctx) = ctx {
        let event = AccountSwitchEvent {
            session_id: session_id.to_owned(),
            provider_id: provider_id.to_owned(),
            from_account_id: from_account_id.to_owned(),
            loop_turn_id,
        };
        if let Ok(payload) = Payload::json(&event) {
            let _ = ctx.emit(TOPIC_ACCOUNT_SWITCH, payload).await;
        }
    }
}

struct EligibilityCheck<'a> {
    model: &'a str,
    now_ms: i64,
    policy: RoutingPolicy,
}

fn is_eligible_candidate(
    store: &AccountStore,
    state: &QuotaState,
    acc: &AccountRecord,
    check: &EligibilityCheck<'_>,
) -> bool {
    if acc.state != AccountState::Active {
        return false;
    }
    if active_cooldown_remaining_ms(state, &acc.id, check.model, check.now_ms).is_some() {
        return false;
    }
    let now_secs = check.now_ms / 1000;
    if freshly_spent(store, state, acc, check.model, now_secs).is_some() {
        return false;
    }
    compute_rank(state.readings.get(&acc.id), check.model, now_secs, check.policy).health
        == QuotaHealth::Clear
}

pub(super) fn unavailable_from_error(err: QuotaError) -> AcquireAccountRes {
    let (code, retry_after_ms) = match &err {
        QuotaError::NoAccounts(_) => ("no_accounts", None),
        QuotaError::AllSpent { retry_after } => ("quota_spent", retry_after.map(duration_to_u64_ms)),
        QuotaError::Cooldown { retry_after } => ("cooldown", Some(duration_to_u64_ms(*retry_after))),
        QuotaError::Store(_) => ("store_error", None),
        QuotaError::LockPoisoned => ("lock_poisoned", None),
    };
    AcquireAccountRes::Unavailable {
        code: code.to_owned(),
        message: err.to_string(),
        retry_after_ms,
    }
}

pub(super) fn duration_to_u64_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn recovery_retry_after(recovery: Option<i64>, now_secs: i64) -> Option<Duration> {
    recovery.and_then(|rec| {
        u64::try_from(rec.saturating_sub(now_secs))
            .ok()
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
    })
}

async fn emit_ui_updated(ctx: Option<&Context>, kind: &str) {
    if let Some(ctx) = ctx
        && let Ok(payload) = Payload::json(&json!({ "kind": kind, "plugin_id": PLUGIN_ID }))
    {
        let _ = ctx.emit(topics::UI_UPDATED, payload).await;
    }
}
