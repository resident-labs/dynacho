use dyna_accounts_contracts::{
    ACQUIRE_ACCOUNT, AUTH_RETRY_COOLDOWN_CODE, AUTH_RETRY_COOLDOWN_MS, AccountOutcome,
    AcquireAccountReq, AcquireAccountRes, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
    MODEL_CAPACITY_COOLDOWN_CODE, MODEL_CAPACITY_DEFAULT_COOLDOWN_SECS,
    MODEL_CAPACITY_MAX_COOLDOWN_SECS, REPORT_OUTCOME, ReportOutcomeReq,
};
use nacho_contracts::agent::PreTurnPayload;
use nacho_contracts::providers::{ProviderErrorKind, non_default_account_id};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;

use crate::manifest::ACCOUNTS_SERVICE;
use crate::pinned;
use crate::state::{ActiveTurn, PoolState};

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
    let quota_handoff = pinned::supports_quota_handoff(ctx, &provider_id).await?;
    let continuing = !quota_handoff && payload.turn_id > 1;
    let requested = if quota_handoff {
        pinned::requested_account(ctx, &provider_id, &payload).await?
    } else {
        non_default_account_id(payload.model_config.account_id.as_deref())
    };
    if let Some(account_id) = requested {
        if quota_handoff {
            payload.abort_reason =
                pinned::denial(ctx, &provider_id, &payload.model_config.model, &account_id).await?;
        }
        if payload.abort_reason.is_none() {
            apply_account(state, &mut payload, &provider_id, account_id, continuing);
        }
        return Payload::json(&payload);
    }
    if !quota_handoff && !provider_has_accounts(ctx, &provider_id).await {
        return Payload::json(&payload);
    }
    let acq_req = AcquireAccountReq {
        provider_id: provider_id.clone(),
        model: payload.model_config.model.clone(),
        session_id: non_empty(Some(&payload.session_id)).map(str::to_owned),
        continuing,
        previous_account_id: None,
        requested_account_id: None,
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
        None => AccountOutcome::Success,
        Some(message) => {
            let Some(outcome) = classify_done_error(event.error_code.as_deref(), message) else {
                return Ok(());
            };
            outcome
        }
    };
    let req = ReportOutcomeReq {
        provider_id: turn.provider_id,
        account_id,
        model: turn.model,
        session_id: Some(event.session_id),
        loop_turn_id: event.turn_id,
        continuing: turn.continuing,
        outcome,
    };
    let _ = ctx
        .call_service(ACCOUNTS_SERVICE, REPORT_OUTCOME, Payload::json(&req)?)
        .await;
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
        AcquireAccountRes::Switch { .. } => {
            payload.abort_reason = Some(
                "account_switch: this session must start a fresh conversation on another account."
                    .to_owned(),
            );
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
    if code == AUTH_RETRY_COOLDOWN_CODE {
        return Some(AccountOutcome::Cooldown {
            duration_ms: AUTH_RETRY_COOLDOWN_MS,
            model_scoped: false,
        });
    }
    if code == MODEL_CAPACITY_COOLDOWN_CODE {
        return Some(AccountOutcome::Cooldown {
            duration_ms: parse_retry_after_secs(message)
                .unwrap_or(MODEL_CAPACITY_DEFAULT_COOLDOWN_SECS)
                .min(MODEL_CAPACITY_MAX_COOLDOWN_SECS)
                * 1000,
            model_scoped: true,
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
