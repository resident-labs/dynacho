use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::{
    AUTH_RETRY_COOLDOWN_CODE, MODEL_CAPACITY_COOLDOWN_CODE, is_active_for_provider,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::providers::{ProviderErrorKind, non_default_account_id};
use nacho_kernel::KernelError;

use crate::now_unix_secs;
use crate::refresh::{RefreshError, RefreshMode};
use crate::store::{AccountRecord, AccountState, Vendor};
use crate::vendor::{ErrorClassification, VendorAdapter, VendorError};
use crate::{DynaModelPoolPlugin, store_to_kernel_err, vendor_to_kernel_err};

enum CompleteFailure {
    Vendor(VendorError),
    Cooldown(VendorError),
}

impl DynaModelPoolPlugin {
    pub(crate) async fn execute_complete(
        &self,
        vendor: Vendor,
        adapter: &Arc<dyn VendorAdapter>,
        req: CompleteReq,
    ) -> Result<CompleteRes, KernelError> {
        let account = self
            .resolve_account(vendor, req.config.account_id.as_deref())
            .await?;
        self.complete_with_refresh(adapter.as_ref(), &account, req)
            .await
            .map_err(|failure| classify_complete_failure(adapter.as_ref(), failure))
    }

    async fn resolve_account(
        &self,
        vendor: Vendor,
        account_id: Option<&str>,
    ) -> Result<AccountRecord, KernelError> {
        if let Some(id) = non_default_account_id(account_id) {
            let provider_id = vendor.provider_id();
            let accounts = self.registered_accounts(provider_id).await?;
            if !accounts.iter().any(|account| {
                account.id == id
                    && is_active_for_provider(&account.provider_id, account.state, provider_id)
            }) {
                return Err(KernelError::plugin(
                    "account_pin_unavailable",
                    format!(
                        "the pinned account must be active and registered for provider '{provider_id}'"
                    ),
                ));
            }
            return self
                .store
                .get_account(&id)
                .map_err(store_to_kernel_err)?
                .ok_or_else(|| {
                    KernelError::plugin("not_found", "missing credentials for the pinned account")
                });
        }
        self.active_account_for(vendor).await.ok_or_else(|| {
            KernelError::plugin(
                "not_found",
                format!("no credentials for provider '{}'", vendor.provider_id()),
            )
        })
    }

    async fn complete_with_refresh(
        &self,
        adapter: &dyn VendorAdapter,
        account: &AccountRecord,
        req: CompleteReq,
    ) -> Result<CompleteRes, CompleteFailure> {
        let now = now_unix_secs();
        let active =
            if account.grant.expires_at <= now.saturating_add(self.refresh.fresh_margin_secs()) {
                match self
                    .refresh
                    .refresh_account(&account.id, adapter, RefreshMode::OnDemand, now)
                    .await
                {
                    Ok(refreshed) => refreshed,
                    Err(RefreshError::Quarantined { state, reason, .. }) => {
                        return Err(refresh_refusal_failure(state, reason));
                    }
                    Err(_) => account.clone(),
                }
            } else {
                account.clone()
            };
        let mut retry_available = true;
        match adapter
            .complete_with_retry_budget(&active, req.clone(), &mut retry_available)
            .await
        {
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
                    .map_err(|refresh_err| match refresh_err {
                        RefreshError::Quarantined { state, reason, .. } => {
                            refresh_refusal_failure(state, reason)
                        }
                        _ => CompleteFailure::Cooldown(err),
                    })?;
                match adapter
                    .complete_with_retry_budget(&refreshed, req, &mut retry_available)
                    .await
                {
                    Err(retry_err) if is_auth_refusal(adapter.classify_error(&retry_err)) => {
                        Err(CompleteFailure::Cooldown(retry_err))
                    }
                    other => other.map_err(CompleteFailure::Vendor),
                }
            }
            Err(err) => Err(CompleteFailure::Vendor(err)),
        }
    }
}

fn is_auth_refusal(classification: ErrorClassification) -> bool {
    matches!(
        classification,
        ErrorClassification::Unauthorized | ErrorClassification::Quarantine { .. }
    )
}

fn refresh_refusal_failure(state: AccountState, reason: String) -> CompleteFailure {
    CompleteFailure::Vendor(VendorError::InvalidGrant {
        permanent: state == AccountState::SignInExpired,
        message: reason,
    })
}

fn classify_complete_failure(adapter: &dyn VendorAdapter, failure: CompleteFailure) -> KernelError {
    match failure {
        CompleteFailure::Vendor(err) => classify_complete_error(adapter, err),
        CompleteFailure::Cooldown(err) => {
            KernelError::plugin(AUTH_RETRY_COOLDOWN_CODE, err.to_string())
        }
    }
}

fn classify_complete_error(adapter: &dyn VendorAdapter, err: VendorError) -> KernelError {
    match adapter.classify_error(&err) {
        ErrorClassification::QuotaRefusal { retry_after, .. } => KernelError::plugin(
            ProviderErrorKind::RateLimited.code(),
            format_rate_limit_message(&err, retry_after),
        ),
        ErrorClassification::Cooldown {
            duration,
            model_scoped,
        } => KernelError::plugin(
            if model_scoped {
                MODEL_CAPACITY_COOLDOWN_CODE
            } else {
                ProviderErrorKind::RateLimited.code()
            },
            format_rate_limit_message(&err, Some(duration)),
        ),
        ErrorClassification::Unauthorized | ErrorClassification::Quarantine { .. } => {
            KernelError::plugin(ProviderErrorKind::AuthExpired.code(), err.to_string())
        }
        ErrorClassification::Transient | ErrorClassification::Fatal => vendor_to_kernel_err(err),
    }
}

fn format_rate_limit_message(err: &VendorError, retry_after: Option<Duration>) -> String {
    let message = err.to_string().replace("retry_after_secs=", "retry_after_secs: ");
    match retry_after.map(|d| d.as_secs()).filter(|&s| s > 0) {
        Some(secs) => format!("{message} (retry_after_secs={secs})"),
        None => message,
    }
}
