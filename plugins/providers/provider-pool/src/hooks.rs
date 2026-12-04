use dyna_accounts_contracts::{
    ACQUIRE_ACCOUNT, AccountOutcome, AcquireAccountReq, AcquireAccountRes, LIST_ACCOUNTS,
    ListAccountsReq, ListAccountsRes, REPORT_OUTCOME, ReportOutcomeReq, ReportOutcomeRes,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::providers::{ProviderErrorKind, non_default_account_id};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;

use crate::manifest::ACCOUNTS_SERVICE;
use crate::pinned;
use crate::state::{ActiveTurn, PendingHandoff, PoolState};

#[derive(Debug, Deserialize)]
struct AgentDoneEvent {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    turn_id: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

pub(crate) async fn on_pre_turn(
    state: &PoolState,
    ctx: &Context,
    input: Payload,
) -> Result<Payload, KernelError> {
    let mut payload: PreTurnPayload = input.parse_json()?;
    if non_empty(payload.abort_reason.as_deref()).is_some() {
        return Payload::json(&payload);
    }
    let provider_id = payload.model_config.provider.trim().to_owned();
    if provider_id.is_empty() {
        return Payload::json(&payload);
    }
    let stays_on_account = pinned::stays_on_account(ctx, &provider_id).await?;
    let continuing = !stays_on_account
        && payload.turn_id > 1
        && state.get_handoff(&payload.session_id).is_none();
    let requested = if stays_on_account {
        pinned::requested_account(ctx, &provider_id, &payload).await?
    } else {
        non_default_account_id(payload.model_config.account_id.as_deref())
    };
    if let Some(account_id) = requested {
        if stays_on_account {
            payload.abort_reason =
                pinned::denial(ctx, &provider_id, &payload.model_config.model, &account_id).await?;
        }
        if payload.abort_reason.is_none() {
            apply_account(state, &mut payload, &provider_id, account_id, continuing);
        }
        return Payload::json(&payload);
    }
    if !stays_on_account && !provider_has_accounts(ctx, &provider_id).await {
        return Payload::json(&payload);
    }
    let acq_req = AcquireAccountReq {
        provider_id: provider_id.clone(),
        model: payload.model_config.model.clone(),
        session_id: non_empty(Some(&payload.session_id)).map(str::to_owned),
        continuing,
        tried: Vec::new(),
    };
    let res: AcquireAccountRes = ctx
        .call_service(ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, Payload::json(&acq_req)?)
        .await?
        .parse_json()?;
    apply_acquire_result(state, &mut payload, &provider_id, continuing, res);
    Payload::json(&payload)
}

pub(crate) async fn on_agent_done(
    state: &PoolState,
    ctx: &Context,
    data: Payload,
) -> Result<(), KernelError> {
    let Ok(event) = data.parse_json::<AgentDoneEvent>() else {
        return Ok(());
    };
    if event.session_id.trim().is_empty() {
        return Ok(());
    }
    let Some(turn) = state.take_turn(&event.session_id, event.turn_id) else {
        return Ok(());
    };
    let account_id = non_empty(event.account_id.as_deref())
        .map(str::to_owned)
        .unwrap_or(turn.account_id);
    let outcome = match event.error.as_deref().and_then(|e| non_empty(Some(e))) {
        None => {
            state.take_handoff(&event.session_id);
            AccountOutcome::Success
        }
        Some(message) => {
            let Some(outcome) = classify_done_error(event.error_code.as_deref(), message) else {
                return Ok(());
            };
            outcome
        }
    };
    let req = ReportOutcomeReq {
        provider_id: turn.provider_id.clone(),
        account_id,
        model: turn.model,
        session_id: Some(event.session_id.clone()),
        continuing: turn.continuing,
        outcome,
    };
    let Ok(out) = ctx
        .call_service(ACCOUNTS_SERVICE, REPORT_OUTCOME, Payload::json(&req)?)
        .await
    else {
        return Ok(());
    };
    if let Ok(ReportOutcomeRes::Switch { from_account_id }) = out.parse_json::<ReportOutcomeRes>() {
        state.record_handoff(PendingHandoff {
            session_id: event.session_id,
            provider_id: turn.provider_id,
            from_account_id,
            reason: event.error,
        });
    }
    Ok(())
}

fn apply_acquire_result(
    state: &PoolState,
    payload: &mut PreTurnPayload,
    provider_id: &str,
    continuing: bool,
    res: AcquireAccountRes,
) {
    match res {
        AcquireAccountRes::Use { account_id } => {
            apply_account(state, payload, provider_id, account_id, continuing);
        }
        AcquireAccountRes::Switch { from_account_id } => {
            state.record_handoff(PendingHandoff {
                session_id: payload.session_id.clone(),
                provider_id: provider_id.to_owned(),
                from_account_id: from_account_id.clone(),
                reason: Some("account_switch".to_owned()),
            });
            payload.abort_reason = Some(format!(
                "account_switch: session '{}' must start a fresh conversation after leaving account '{from_account_id}'",
                payload.session_id
            ));
        }
        AcquireAccountRes::Cooldown { retry_after_ms } => {
            payload.abort_reason = Some(format!(
                "all eligible accounts for '{provider_id}' are cooling down ({retry_after_ms}ms)"
            ));
        }
        AcquireAccountRes::Unavailable { message, .. } => {
            payload.abort_reason = Some(message);
        }
    }
}

fn apply_account(
    state: &PoolState,
    payload: &mut PreTurnPayload,
    provider_id: &str,
    account_id: String,
    continuing: bool,
) {
    payload.model_config.account_id = Some(account_id.clone());
    if !payload.session_id.trim().is_empty() {
        state.record_turn(
            &payload.session_id,
            payload.turn_id,
            ActiveTurn {
                provider_id: provider_id.to_owned(),
                model: payload.model_config.model.clone(),
                account_id,
                continuing,
            },
        );
    }
}

async fn provider_has_accounts(ctx: &Context, provider_id: &str) -> bool {
    let req = ListAccountsReq {
        provider_id: Some(provider_id.to_owned()),
    };
    let Ok(body) = Payload::json(&req) else {
        return false;
    };
    ctx.call_service(ACCOUNTS_SERVICE, LIST_ACCOUNTS, body)
        .await
        .ok()
        .and_then(|out| out.parse_json::<ListAccountsRes>().ok())
        .is_some_and(|res| !res.accounts.is_empty())
}

fn classify_done_error(error_code: Option<&str>, message: &str) -> Option<AccountOutcome> {
    let code = error_code.map(str::trim).unwrap_or_default();
    if code == "account_restricted" {
        return Some(AccountOutcome::Quarantine {
            permanent: true,
            reason: message.to_owned(),
            allow_switch: false,
        });
    }
    match ProviderErrorKind::from_error_code(code) {
        Some(ProviderErrorKind::RateLimited) => Some(AccountOutcome::QuotaRefusal {
            retry_after_secs: parse_retry_after_secs(message),
            model_scoped: false,
        }),
        Some(ProviderErrorKind::AuthExpired) => Some(AccountOutcome::Quarantine {
            permanent: false,
            reason: message.to_owned(),
            allow_switch: true,
        }),
        None => None,
    }
}

fn parse_retry_after_secs(message: &str) -> Option<u64> {
    let (_, retry) = message.rsplit_once(" (retry_after_secs=")?;
    let digits = retry.strip_suffix(')')?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&secs| secs > 0)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}
