use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, AccountOutcome, AcquireAccountReq, AcquireAccountRes,
    REPORT_OUTCOME, ReportOutcomeReq, ReportOutcomeRes,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{KernelError, Payload};

use crate::now_unix_secs;
use crate::refresh::RefreshMode;
use crate::store::{AccountRecord, Vendor};
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};
use crate::{DynaModelPoolPlugin, store_to_kernel_err, vendor_to_kernel_err};

pub const MAX_ADMISSION_COOLDOWN: Duration = Duration::from_secs(60);
pub const MAX_ADMISSION_JITTER: Duration = Duration::from_secs(30);
pub const DEFAULT_TRANSIENT_BACKOFFS: [Duration; 2] =
    [Duration::from_secs(1), Duration::from_secs(4)];

fn is_continuing(req: &CompleteReq) -> bool {
    req.stream_session_id
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        && req.messages.iter().any(|msg| msg.role == "assistant")
}

struct CompleteLoop {
    provider_id: String,
    continuing: bool,
    tried: Vec<String>,
    transient_attempts: usize,
    deadline: tokio::time::Instant,
    last_err: Option<VendorError>,
}

impl DynaModelPoolPlugin {
    pub(crate) async fn execute_complete(
        &self,
        vendor: Vendor,
        adapter: &Arc<dyn VendorAdapter>,
        req: CompleteReq,
    ) -> Result<CompleteRes, KernelError> {
        let mut state = CompleteLoop {
            provider_id: vendor.provider_id().to_owned(),
            continuing: is_continuing(&req),
            tried: Vec::new(),
            transient_attempts: 0,
            deadline: tokio::time::Instant::now() + self.max_cooldown + self.max_jitter,
            last_err: None,
        };
        loop {
            let account_id = match self.acquire_with_admission(&req, &state).await {
                Ok(id) => id,
                Err(err) => {
                    return match state.last_err {
                        Some(v_err) => Err(vendor_to_kernel_err(v_err)),
                        None => Err(err),
                    };
                }
            };
            let account = self
                .store
                .get_account(&account_id)
                .map_err(store_to_kernel_err)?
                .ok_or_else(|| {
                    KernelError::plugin("not_found", format!("missing credentials for {account_id}"))
                })?;
            match self
                .complete_with_refresh(adapter.as_ref(), &account, req.clone())
                .await
            {
                Ok(res) => {
                    self.record_complete_success(adapter, &account, &req, &state)
                        .await;
                    return Ok(res);
                }
                Err(err) => {
                    self.handle_complete_failure(adapter, &req, &mut state, (&account, err))
                        .await?;
                }
            }
        }
    }

    async fn acquire_with_admission(
        &self,
        req: &CompleteReq,
        state: &CompleteLoop,
    ) -> Result<String, KernelError> {
        let ctx = self
            .ctx
            .get()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.model-pool is not mounted"))?;
        loop {
            let acq_req = AcquireAccountReq {
                provider_id: state.provider_id.clone(),
                model: req.config.model.clone(),
                session_id: req.stream_session_id.clone(),
                continuing: state.continuing,
                tried: state.tried.clone(),
            };
            let res: AcquireAccountRes = ctx
                .call_service(ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, Payload::json(&acq_req)?)
                .await?
                .parse_json()?;
            match res {
                AcquireAccountRes::Use { account_id } => return Ok(account_id),
                AcquireAccountRes::Switch { from_account_id } => {
                    return Err(switch_error(
                        req.stream_session_id.as_deref().unwrap_or_default(),
                        &from_account_id,
                    ));
                }
                AcquireAccountRes::Cooldown { retry_after_ms } => {
                    let retry_after = Duration::from_millis(retry_after_ms);
                    let delay = retry_after + compute_jitter(retry_after, self.max_jitter);
                    if !retry_after.is_zero()
                        && retry_after <= self.max_cooldown
                        && tokio::time::Instant::now() + delay <= state.deadline
                    {
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(KernelError::plugin(
                        "cooldown",
                        "all eligible accounts are cooling down",
                    ));
                }
                AcquireAccountRes::Unavailable { code, message, .. } => {
                    return Err(KernelError::plugin(code, message));
                }
            }
        }
    }

    async fn record_complete_success(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        req: &CompleteReq,
        state: &CompleteLoop,
    ) {
        let _ = self
            .report_account_outcome(&account.id, req, state, AccountOutcome::Success)
            .await;
        self.usage
            .refresh_if_stale(Arc::clone(adapter), account.clone());
    }

    async fn handle_complete_failure(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        req: &CompleteReq,
        state: &mut CompleteLoop,
        failed: (&AccountRecord, VendorError),
    ) -> Result<(), KernelError> {
        let (account, err) = failed;
        let class = adapter.classify_error(&err);
        match class {
            ErrorClassification::Fatal => Err(vendor_to_kernel_err(err)),
            ErrorClassification::Transient => {
                if state.continuing {
                    self.retry_continuing_transient(err, state).await
                } else {
                    state.last_err = Some(err);
                    state.tried.push(account.id.clone());
                    Ok(())
                }
            }
            other => {
                self.report_classified_error(adapter, req, state, (account, err, other))
                    .await
            }
        }
    }

    async fn retry_continuing_transient(
        &self,
        err: VendorError,
        state: &mut CompleteLoop,
    ) -> Result<(), KernelError> {
        let Some(&delay) = self.transient_backoffs.get(state.transient_attempts) else {
            return Err(vendor_to_kernel_err(err));
        };
        state.transient_attempts += 1;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    async fn report_classified_error(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        req: &CompleteReq,
        state: &mut CompleteLoop,
        failure: (&AccountRecord, VendorError, ErrorClassification),
    ) -> Result<(), KernelError> {
        let (account, err, class) = failure;
        let outcome = self
            .build_outcome_under_lock(adapter, account, &class)
            .await?;
        let Some(outcome) = outcome else {
            return Ok(());
        };
        let res = self
            .report_account_outcome(&account.id, req, state, outcome)
            .await?;
        if let ReportOutcomeRes::Switch { from_account_id } = res {
            return Err(switch_error(
                req.stream_session_id.as_deref().unwrap_or_default(),
                &from_account_id,
            ));
        }
        if state.continuing {
            if let ErrorClassification::Cooldown { duration, .. } = class
                && !duration.is_zero()
                && duration <= self.max_cooldown
                && tokio::time::Instant::now() + duration <= state.deadline
            {
                return Ok(());
            }
            return Err(vendor_to_kernel_err(err));
        }
        state.last_err = Some(err);
        state.tried.push(account.id.clone());
        Ok(())
    }

    async fn build_outcome_under_lock(
        &self,
        adapter: &Arc<dyn VendorAdapter>,
        account: &AccountRecord,
        class: &ErrorClassification,
    ) -> Result<Option<AccountOutcome>, KernelError> {
        if matches!(class, ErrorClassification::Unauthorized) {
            return Ok(Some(AccountOutcome::Unauthorized));
        }
        let lock = self
            .store
            .account_lock(&account.id)
            .map_err(store_to_kernel_err)?;
        let _guard = lock.lock().await;
        let unchanged = self
            .store
            .has_access_token(&account.id, &account.grant.access_token)
            .map_err(store_to_kernel_err)?;
        if !unchanged {
            return Ok(None);
        }
        match class {
            ErrorClassification::QuotaRefusal {
                retry_after,
                model_scoped,
            } => {
                self.usage.fetch_after_refusal(Arc::clone(adapter), account);
                Ok(Some(AccountOutcome::QuotaRefusal {
                    retry_after_secs: retry_after.map(|d| d.as_secs()),
                    model_scoped: *model_scoped,
                }))
            }
            ErrorClassification::Cooldown {
                duration,
                model_scoped,
            } => Ok(Some(AccountOutcome::Cooldown {
                duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                model_scoped: *model_scoped,
            })),
            ErrorClassification::Quarantine { permanent, reason } => {
                Ok(Some(AccountOutcome::Quarantine {
                    permanent: !*permanent,
                    reason: reason.clone(),
                    allow_switch: true,
                }))
            }
            _ => Ok(None),
        }
    }

    async fn report_account_outcome(
        &self,
        account_id: &str,
        req: &CompleteReq,
        state: &CompleteLoop,
        outcome: AccountOutcome,
    ) -> Result<ReportOutcomeRes, KernelError> {
        let Some(ctx) = self.ctx.get() else {
            return Ok(ReportOutcomeRes::Ok);
        };
        let report = ReportOutcomeReq {
            provider_id: state.provider_id.clone(),
            account_id: account_id.to_owned(),
            model: req.config.model.clone(),
            session_id: req.stream_session_id.clone(),
            continuing: state.continuing,
            outcome,
        };
        ctx.call_service(ACCOUNTS_SERVICE, REPORT_OUTCOME, Payload::json(&report)?)
            .await?
            .parse_json()
    }

    async fn complete_with_refresh(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
        req: CompleteReq,
    ) -> Result<CompleteRes, VendorError> {
        let now = now_unix_secs();
        let active =
            if account.grant.expires_at <= now.saturating_add(self.refresh.fresh_margin_secs()) {
                self.refresh
                    .refresh_account(&account.id, adapter, RefreshMode::OnDemand, now)
                    .await
                    .unwrap_or_else(|_| account.clone())
            } else {
                account.clone()
            };
        match adapter.complete(&active, req.clone()).await {
            Ok(res) => Ok(res),
            Err(err)
                if matches!(
                    adapter.classify_error(&err),
                    ErrorClassification::Unauthorized
                ) =>
            {
                let mode = RefreshMode::ForceIfUnchanged {
                    expected_access_token: active.grant.access_token.clone(),
                };
                let refreshed = self
                    .refresh
                    .refresh_account(&active.id, adapter, mode, now_unix_secs())
                    .await
                    .map_err(|_| err)?;
                adapter.complete(&refreshed, req).await
            }
            Err(err) => Err(err),
        }
    }
}

fn switch_error(session_id: &str, from_account_id: &str) -> KernelError {
    KernelError::plugin(
        "account_switch",
        format!(
            "session '{session_id}' must start a fresh conversation after leaving account '{from_account_id}'"
        ),
    )
}

fn compute_jitter(retry_after: Duration, max_jitter: Duration) -> Duration {
    if max_jitter.is_zero() {
        return Duration::ZERO;
    }
    let tenth = retry_after / 10;
    let bound = tenth.max(Duration::from_millis(1)).min(max_jitter);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let bound_nanos = u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX).max(1);
    Duration::from_nanos(nanos % bound_nanos)
}
