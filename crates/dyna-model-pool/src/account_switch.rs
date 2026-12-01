use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{KernelError, Payload};
use serde::Serialize;

use crate::quota::{QuotaError, now_unix_ms};
use crate::quota_continuing::ContinuingAccountStatus;
use crate::store::{AccountRecord, Vendor};
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};
use crate::{DynaModelPoolPlugin, quota_to_kernel_err, vendor_to_kernel_err};

pub const ACCOUNT_SWITCH_TOPIC: &str = "dyna.model_pool.account_switch";
pub const DEFAULT_TRANSIENT_BACKOFFS: [Duration; 2] =
    [Duration::from_secs(1), Duration::from_secs(4)];

#[derive(Debug, Clone, Copy)]
pub(crate) struct ContinuingRoute<'a> {
    pub vendor: Vendor,
    pub session_id: &'a str,
    pub affinity_id: &'a str,
}

#[derive(Debug, Serialize)]
struct AccountSwitchPayload {
    session_id: String,
    vendor: Vendor,
    from_account_id: String,
}

struct ContinuingStep<'a> {
    adapter: &'a Arc<dyn VendorAdapter>,
    model: &'a str,
    cooldown_deadline: tokio::time::Instant,
    transient_attempts: usize,
}

pub(crate) fn continuing_session_id(req: &CompleteReq) -> Option<String> {
    let session_id = req.stream_session_id.as_deref().filter(|s| !s.is_empty())?;
    req.messages
        .iter()
        .any(|msg| msg.role == "assistant")
        .then(|| session_id.to_owned())
}

impl DynaModelPoolPlugin {
    pub(crate) async fn execute_continuing_complete(
        &self,
        route: ContinuingRoute<'_>,
        adapter: &Arc<dyn VendorAdapter>,
        req: CompleteReq,
    ) -> Result<CompleteRes, KernelError> {
        if self.soft_pin_requests_switch(route, &req.config.model)? {
            return Err(self.trigger_account_switch(route).await);
        }
        let admission = self.quota.admission_config();
        let mut step = ContinuingStep {
            adapter,
            model: &req.config.model,
            cooldown_deadline: tokio::time::Instant::now()
                + admission.max_cooldown
                + admission.max_jitter,
            transient_attempts: 0,
        };
        loop {
            let account = self.acquire_continuing_account(route, &step).await?;
            match self
                .complete_with_refresh(adapter.as_ref(), &account, req.clone())
                .await
            {
                Ok(res) => {
                    self.record_success(adapter, &account, Some(route.session_id))
                        .await;
                    return Ok(res);
                }
                Err(err) => {
                    self.handle_continuing_error(route, &account, err, &mut step)
                        .await?;
                }
            }
        }
    }

    fn soft_pin_requests_switch(
        &self,
        route: ContinuingRoute<'_>,
        model: &str,
    ) -> Result<bool, KernelError> {
        let Some(pin_id) = self
            .quota
            .get_soft_pin(route.session_id, route.vendor)
            .map_err(quota_to_kernel_err)?
        else {
            return Ok(false);
        };
        if pin_id == route.affinity_id {
            return Ok(false);
        }
        self.quota
            .is_soft_pin_eligible(route.vendor, model, &pin_id, now_unix_ms())
            .map_err(quota_to_kernel_err)
    }

    async fn acquire_continuing_account(
        &self,
        route: ContinuingRoute<'_>,
        step: &ContinuingStep<'_>,
    ) -> Result<AccountRecord, KernelError> {
        let status = self
            .quota
            .wait_for_continuing_account(
                route.vendor,
                step.model,
                route.affinity_id,
                step.cooldown_deadline,
            )
            .await
            .map_err(quota_to_kernel_err)?;
        match status {
            ContinuingAccountStatus::Ready(account) => Ok(account),
            ContinuingAccountStatus::Cooldown { retry_after } => {
                Err(quota_to_kernel_err(QuotaError::Cooldown { retry_after }))
            }
            ContinuingAccountStatus::Unusable(quota_err) => {
                if self.has_other_eligible(route, step.model)? {
                    Err(self.trigger_account_switch(route).await)
                } else {
                    Err(quota_to_kernel_err(quota_err))
                }
            }
        }
    }

    async fn handle_continuing_error(
        &self,
        route: ContinuingRoute<'_>,
        account: &AccountRecord,
        err: VendorError,
        step: &mut ContinuingStep<'_>,
    ) -> Result<(), KernelError> {
        let class = step.adapter.classify_error(&err);
        match class {
            ErrorClassification::QuotaRefusal { retry_after, .. } => {
                self.record_failure(step.adapter, account, step.model, class)
                    .await?;
                self.switch_or_err(
                    route,
                    step.model,
                    quota_to_kernel_err(QuotaError::AllSpent { retry_after }),
                )
                .await
            }
            ErrorClassification::Quarantine { .. } => {
                self.record_failure(step.adapter, account, step.model, class)
                    .await?;
                self.switch_or_err(route, step.model, vendor_to_kernel_err(err))
                    .await
            }
            ErrorClassification::Unauthorized => {
                self.switch_or_err(route, step.model, vendor_to_kernel_err(err))
                    .await
            }
            ErrorClassification::Cooldown { duration, .. } => {
                self.record_failure(step.adapter, account, step.model, class)
                    .await?;
                let max_cd = self.quota.admission_config().max_cooldown;
                if !duration.is_zero()
                    && duration <= max_cd
                    && tokio::time::Instant::now() + duration <= step.cooldown_deadline
                {
                    Ok(())
                } else {
                    Err(quota_to_kernel_err(QuotaError::Cooldown {
                        retry_after: duration,
                    }))
                }
            }
            ErrorClassification::Transient => self.retry_transient(err, step).await,
            ErrorClassification::Fatal => Err(vendor_to_kernel_err(err)),
        }
    }

    async fn retry_transient(
        &self,
        err: VendorError,
        step: &mut ContinuingStep<'_>,
    ) -> Result<(), KernelError> {
        let Some(&delay) = self.transient_backoffs.get(step.transient_attempts) else {
            return Err(vendor_to_kernel_err(err));
        };
        step.transient_attempts += 1;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    async fn switch_or_err(
        &self,
        route: ContinuingRoute<'_>,
        model: &str,
        fallback: KernelError,
    ) -> Result<(), KernelError> {
        if self.has_other_eligible(route, model)? {
            Err(self.trigger_account_switch(route).await)
        } else {
            Err(fallback)
        }
    }

    fn has_other_eligible(
        &self,
        route: ContinuingRoute<'_>,
        model: &str,
    ) -> Result<bool, KernelError> {
        self.quota
            .has_other_eligible_account(route.vendor, model, route.affinity_id, now_unix_ms())
            .map_err(quota_to_kernel_err)
    }

    async fn trigger_account_switch(&self, route: ContinuingRoute<'_>) -> KernelError {
        if self
            .quota
            .get_soft_pin(route.session_id, route.vendor)
            .ok()
            .flatten()
            .as_deref()
            == Some(route.affinity_id)
        {
            let _ = self.quota.clear_soft_pin(route.session_id, route.vendor);
        }
        if let Some(ctx) = self.ctx.get() {
            let event = AccountSwitchPayload {
                session_id: route.session_id.to_owned(),
                vendor: route.vendor,
                from_account_id: route.affinity_id.to_owned(),
            };
            if let Ok(payload) = Payload::json(&event) {
                let _ = ctx.emit(ACCOUNT_SWITCH_TOPIC, payload).await;
            }
        }
        KernelError::plugin(
            "account_switch",
            format!(
                "session '{}' must start a fresh conversation after leaving account '{}'",
                route.session_id, route.affinity_id
            ),
        )
    }
}
