use dyna_accounts_contracts::{
    ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, AccountProvider, AcquireAccountReq, AcquireAccountRes,
    LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ROUTING_SNAPSHOT, RoutingSnapshotReq,
    RoutingSnapshotRes, SessionBindingRes,
};
use nacho_contracts::agent::LoopCheckpoint;
use nacho_contracts::providers::non_default_account_id;
use nacho_contracts::services;
use nacho_contracts::session::{CheckpointGetReq, CheckpointGetRes};
use serde_json::Value;

use crate::account_switch::{self, Continuation, FreshSwitchRecord};
use crate::handoff_state::AdmittedTurn;
use crate::host::{Host, HostError, call_json};
use crate::profile::TurnModel;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub provider_id: String,
    pub model: String,
    pub previous_account_id: Option<String>,
    pub requested_account_id: Option<String>,
    pub continuing: bool,
    pub excluded_account_id: Option<String>,
}

pub(crate) fn selection(
    profile: &TurnModel,
    previous: Option<&AdmittedTurn>,
    checkpoint: Option<&LoopCheckpoint>,
    native: &SessionBindingRes,
    continuation: Option<&Continuation>,
) -> Selection {
    let config = &profile.model_config;
    let api = profile.api_binding.as_ref();
    let provider_id = api.map_or(config.provider.as_str(), |binding| &binding.provider_id);
    let model = api.map_or(config.model.as_str(), |binding| &binding.model);
    let previous_account = native
        .owner
        .as_ref()
        .filter(|owner| owner.provider_id == provider_id)
        .map(|owner| owner.account_id.as_str())
        .or_else(|| {
            previous
                .filter(|turn| turn.binding.provider == provider_id)
                .map(|turn| turn.binding.account.as_str())
        })
        .or_else(|| {
            checkpoint
                .filter(|checkpoint| checkpoint.model_config.provider == provider_id)
                .and_then(|checkpoint| checkpoint.model_config.account_id.as_deref())
        });
    let (excluded_account_id, recovered_account) = match continuation {
        Some(Continuation::AccountChange { provider, from }) if provider == provider_id => {
            (Some(from.as_str()), None)
        }
        Some(Continuation::NativeRecovery { provider, account }) if provider == provider_id => {
            (None, Some(account.as_str()))
        }
        _ => (None, None),
    };
    Selection {
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
        previous_account_id: non_default_account_id(previous_account),
        requested_account_id: non_default_account_id(
            config.account_id.as_deref().or(recovered_account),
        ),
        continuing: previous.map_or(checkpoint.is_some(), |turn| turn.binding.provider == provider_id),
        excluded_account_id: excluded_account_id.map(str::to_owned),
    }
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
                    from_account_id,
                    room_turn_id: Some(request.room_turn_id.to_owned()),
                },
            )
            .await?;
            Err(HostError::new(
                "account_switch",
                "Starting a fresh conversation on another account.",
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
        "The pinned account is not available. Check Settings > Accounts.",
    ))
}
