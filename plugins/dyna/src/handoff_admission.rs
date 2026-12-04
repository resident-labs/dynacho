use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, AccountProvider, AcquireAccountReq, AcquireAccountRes,
    LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ROUTING_SNAPSHOT, RoutingSnapshotReq,
    RoutingSnapshotRes,
};
use nacho_contracts::agent::LoopCheckpoint;
use nacho_contracts::providers::non_default_account_id;
use nacho_contracts::services;
use nacho_contracts::session::{CheckpointGetReq, CheckpointGetRes};
use serde_json::Value;

use crate::account_switch::{self, FreshSwitchRecord};
use crate::host::{Host, HostError, call_json};

pub(crate) async fn providers<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<AccountProvider>, HostError> {
    let listed: ListAccountProvidersRes =
        call_json(host, ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS, &Value::Null).await?;
    Ok(listed.providers)
}

pub(crate) fn provider<'a>(
    providers: &'a [AccountProvider],
    id: &str,
) -> Result<&'a AccountProvider, HostError> {
    providers
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| {
            HostError::new(
                "provider_not_found",
                format!("Provider '{id}' is not available. Check Settings > Accounts."),
            )
        })
}

pub(crate) async fn checkpoint<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<LoopCheckpoint>, HostError> {
    let request = CheckpointGetReq {
        session_id: session_id.to_owned(),
    };
    let res: CheckpointGetRes =
        call_json(host, services::SESSION, "get_checkpoint", &request).await?;
    res.checkpoint
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| HostError::new("checkpoint_decode", error.to_string()))
}

pub(crate) struct AccountRequest<'a> {
    pub session_id: &'a str,
    pub room_turn_id: &'a str,
    pub provider: &'a AccountProvider,
    pub model: &'a str,
    pub explicit: Option<&'a str>,
    pub previous_account: Option<&'a str>,
    pub continuing: bool,
    pub from_account: Option<&'a str>,
}

pub(crate) async fn account<H: Host + ?Sized>(
    host: &H,
    request: AccountRequest<'_>,
) -> Result<String, HostError> {
    let quota_handoff = request.provider.supports_quota_handoff();
    let requested = non_default_account_id(request.explicit);
    if !quota_handoff && let Some(pinned) = requested.as_deref() {
        return require_eligible_pin(host, request.provider, request.model, pinned).await;
    }
    let acquire = AcquireAccountReq {
        provider_id: request.provider.id.clone(),
        model: request.model.to_owned(),
        session_id: Some(request.session_id.to_owned()),
        previous_account_id: request
            .previous_account
            .filter(|_| quota_handoff)
            .map(str::to_owned),
        requested_account_id: requested,
        continuing: request.continuing && request.from_account.is_none(),
        tried: request
            .from_account
            .into_iter()
            .map(str::to_owned)
            .collect(),
    };
    match call_json(host, ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, &acquire).await? {
        AcquireAccountRes::Use { account_id } => Ok(account_id),
        AcquireAccountRes::Switch { from_account_id } => {
            account_switch::remember(
                host,
                request.session_id,
                FreshSwitchRecord {
                    provider_id: request.provider.id.clone(),
                    from_account_id: from_account_id.clone(),
                    room_turn_id: Some(request.room_turn_id.to_owned()),
                },
            )
            .await?;
            Err(HostError::new(
                "account_switch",
                format!("Starting a fresh conversation after leaving account '{from_account_id}'."),
            ))
        }
        AcquireAccountRes::Cooldown { retry_after_ms } => Err(HostError::new(
            "account_cooldown",
            format!("All eligible accounts are cooling down (retry after {retry_after_ms} ms)."),
        )),
        AcquireAccountRes::Unavailable { code, message, .. } => {
            let message = if code == "no_accounts" {
                let name = &request.provider.name;
                format!(
                    "No eligible account for {name}. Connect or resume an account for {name} in Settings > Accounts, then resend your message."
                )
            } else {
                message
            };
            Err(HostError::new(&code, message))
        }
    }
}

async fn require_eligible_pin<H: Host + ?Sized>(
    host: &H,
    provider: &AccountProvider,
    model: &str,
    pinned: &str,
) -> Result<String, HostError> {
    let gate = RoutingSnapshotReq {
        provider_id: provider.id.clone(),
        model: model.to_owned(),
    };
    let snapshot: RoutingSnapshotRes =
        call_json(host, ACCOUNTS_SERVICE, ROUTING_SNAPSHOT, &gate).await?;
    if snapshot
        .accounts
        .iter()
        .any(|account| account.account_id == pinned && account.rank.is_some())
    {
        return Ok(pinned.to_owned());
    }
    Err(HostError::new(
        "account_pin_unavailable",
        format!("Pinned account '{pinned}' is not available. Check Settings > Accounts."),
    ))
}
