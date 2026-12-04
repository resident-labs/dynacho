use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ProviderCapability, ROUTING_SNAPSHOT,
    RoutingAccountView, RoutingSnapshotReq, RoutingSnapshotRes,
};
use nacho_contracts::agent::{LoopCheckpoint, PreTurnPayload};
use nacho_contracts::providers::non_default_account_id;
use nacho_contracts::session::{CheckpointGetReq, CheckpointGetRes};
use nacho_kernel::{Context, KernelError, Payload};

use crate::manifest::{ACCOUNTS_SERVICE, SESSION_SERVICE};

pub(crate) async fn stays_on_account(
    ctx: &Context,
    provider_id: &str,
) -> Result<bool, KernelError> {
    let providers: ListAccountProvidersRes = ctx
        .call_service(ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS, Payload::empty())
        .await?
        .parse_json()?;
    Ok(providers.providers.iter().any(|provider| {
        provider.id == provider_id
            && provider
                .capabilities
                .contains(&ProviderCapability::StayOnAccount)
    }))
}

pub(crate) async fn requested_account(
    ctx: &Context,
    provider_id: &str,
    payload: &PreTurnPayload,
) -> Result<Option<String>, KernelError> {
    let req = CheckpointGetReq {
        session_id: payload.session_id.clone(),
    };
    let stored: CheckpointGetRes = ctx
        .call_service(SESSION_SERVICE, "get_checkpoint", Payload::json(&req)?)
        .await?
        .parse_json()?;
    let checkpoint = stored
        .checkpoint
        .map(serde_json::from_value::<LoopCheckpoint>)
        .transpose()
        .map_err(|err| KernelError::plugin("checkpoint_decode", err.to_string()))?;
    let pinned = checkpoint
        .filter(|cp| cp.model_config.provider.trim() == provider_id)
        .and_then(|cp| non_default_account_id(cp.model_config.account_id.as_deref()));
    Ok(pinned.or_else(|| non_default_account_id(payload.model_config.account_id.as_deref())))
}

pub(crate) async fn denial(
    ctx: &Context,
    provider_id: &str,
    model: &str,
    account_id: &str,
) -> Result<Option<String>, KernelError> {
    let req = RoutingSnapshotReq {
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
    };
    let snapshot: RoutingSnapshotRes = ctx
        .call_service(ACCOUNTS_SERVICE, ROUTING_SNAPSHOT, Payload::json(&req)?)
        .await?
        .parse_json()?;
    let account = snapshot
        .accounts
        .into_iter()
        .find(|a| a.account_id == account_id);
    if account.as_ref().is_some_and(|a| a.rank.is_some()) {
        return Ok(None);
    }
    let detail = account.map_or_else(
        || "was removed or is unavailable".to_owned(),
        blocked_detail,
    );
    Ok(Some(format!(
        "Account '{account_id}' for '{provider_id}' {detail}. This session won't switch accounts. Check Settings > Accounts."
    )))
}

fn blocked_detail(account: RoutingAccountView) -> String {
    let mut detail = match account.state.as_str() {
        "spent" => "is limited",
        "quarantined" => "is paused",
        "sign_in_expired" => "is signed out",
        "staged" => "is still being set up",
        "cooldown" => "is cooling down",
        _ => "is unavailable",
    }
    .to_owned();
    if let Some(reason) = account.reason.filter(|reason| reason != "quota_spent") {
        detail.push_str(": ");
        detail.push_str(&reason);
    }
    if let Some(deadline) = account.deadline {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let minutes = u64::try_from(deadline)
            .unwrap_or_default()
            .saturating_sub(now)
            .div_ceil(60);
        detail.push_str(&format!(
            " (eligible in about {}h {}m)",
            minutes / 60,
            minutes % 60
        ));
    }
    detail
}
