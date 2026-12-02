use std::sync::Arc;
use std::sync::atomic::Ordering;

use dyna_accounts_contracts::AccountOutcome;
use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes, PreTurnPayload};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_contracts::tools::CancelTurnReq;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::acp::PromptInput;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::turn::{
    AgentCliState, TurnContext, TurnLaunchInput, classify_terminal_error, drive_prompt,
    prepare_turn, report_outcome, vendor_for,
};
use crate::vendor::{AcpVendor, TurnErrorKind};

pub(crate) fn on_pre_turn(state: &AgentCliState, input: Value) -> Result<Value, HostError> {
    let mut payload: PreTurnPayload = decode(input)?;
    if non_empty(payload.external_loop_service.as_deref()).is_some()
        || non_empty(payload.abort_reason.as_deref()).is_some()
    {
        return encode(&payload);
    }
    let provider_id = payload.model_config.provider.trim();
    if state.vendors.contains_key(provider_id) {
        payload.external_loop_service = Some(SERVICE.to_owned());
    }
    encode(&payload)
}

pub(crate) async fn run_external_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: ExternalTurnReq,
) -> Result<ExternalTurnRes, HostError> {
    let preferred_account = non_empty(req.account_id.as_deref()).or_else(|| {
        non_empty(req.model_config.account_id.as_deref()).filter(|id| *id != DEFAULT_ACCOUNT_ID)
    });
    let input = TurnLaunchInput {
        session_id: &req.session_id,
        provider: &req.model_config.provider,
        model: &req.model_config.model,
        prompt: &req.prompt,
        account_id: preferred_account,
        system_prompt: Some(req.system_prompt.as_deref().unwrap_or_default()),
    };
    let ctx = match prepare_turn(state, host, input).await {
        Ok(ctx) => ctx,
        Err(err) if matches!(err.code.as_str(), "account_switch" | "no_account") => {
            return Ok(error_result(err.code, err.message));
        }
        Err(err) => return Err(err),
    };
    let vendor = vendor_for(state, &ctx.provider_id)?;
    execute_external_prompt(state, host, &vendor, &ctx, (&req.session_id, &req.images)).await
}

pub(crate) async fn cancel_external_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: CancelTurnReq,
) -> Result<(), HostError> {
    let res = state
        .supervisor
        .cancel_turn(&req.session_id, state.cancel_timeout)
        .await;
    events::clear_stream(host, &req.session_id).await;
    res
}

async fn execute_external_prompt<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    ctx: &TurnContext,
    turn: (&str, &[ImageAttachment]),
) -> Result<ExternalTurnRes, HostError> {
    let (session_id, images) = turn;
    ctx.managed.cancel_requested.store(false, Ordering::SeqCst);
    let guard = ctx.managed.enter_prompt();
    let acct_dir = state.account_dir(&ctx.provider_id, &ctx.account_id);
    for attempt in 0..=state.retry_delays.len() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompt_fut = ctx.managed.client.session_prompt(
            &ctx.managed.acp_session_id,
            PromptInput {
                text: &ctx.effective_prompt,
                images,
            },
            None,
            tx,
        );
        let mut projection = TurnProjection::default();
        let res = drive_prompt(host, session_id, prompt_fut, &mut rx, &mut projection).await;
        if was_cancelled(ctx, &res) {
            drop(guard);
            events::flush_partial_assistant(host, session_id, &projection).await?;
            return Ok(ok_result("Stopped.".to_owned()));
        }
        match res {
            Ok(_) => {
                let _ = report_outcome(host, ctx, session_id, AccountOutcome::Success).await;
                ctx.managed
                    .running_step
                    .store(projection.steps, Ordering::Relaxed);
                drop(guard);
                return Ok(ok_result(projection.segment_text));
            }
            Err(err) => {
                let raw = format!("{}: {}", err.code, err.message);
                let kind = vendor.classify_error(&acct_dir, &ctx.managed.acp_session_id, &raw);
                if matches!(kind, TurnErrorKind::Transient { .. })
                    && attempt < state.retry_delays.len()
                {
                    tokio::time::sleep(state.retry_delays[attempt]).await;
                    continue;
                }
                drop(guard);
                let (code, message, _) =
                    classify_terminal_error(host, ctx, session_id, kind).await?;
                return Ok(error_result(code.to_owned(), message));
            }
        }
    }
    drop(guard);
    Ok(error_result(
        "acp_turn_failed".to_owned(),
        "exhausted retries".to_owned(),
    ))
}

fn was_cancelled(ctx: &TurnContext, res: &Result<Value, HostError>) -> bool {
    ctx.managed.cancel_requested.swap(false, Ordering::SeqCst)
        || res
            .as_ref()
            .ok()
            .and_then(|v| v.get("stopReason").and_then(Value::as_str))
            == Some("cancelled")
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn ok_result(answer: String) -> ExternalTurnRes {
    ExternalTurnRes {
        answer,
        error: None,
        error_code: None,
    }
}

fn error_result(code: String, message: String) -> ExternalTurnRes {
    ExternalTurnRes {
        answer: String::new(),
        error: Some(message),
        error_code: Some(code),
    }
}
