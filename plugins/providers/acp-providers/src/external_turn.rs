use std::sync::Arc;
use std::sync::atomic::Ordering;

use dyna_accounts_contracts::{LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes, ProviderCapability};
use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes, PreTurnPayload};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::tools::CancelTurnReq;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::PromptInput;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, HostFuture, call_json, decode, encode};
use crate::manifest::{ACCOUNTS_SERVICE, SERVICE};
use crate::turn::{
    AgentCliState, TurnContext, TurnLaunchInput, classify_terminal_error, drive_prompt,
    prepare_turn, vendor_for,
};
use crate::vendor::{AcpVendor, TurnErrorKind};

pub(crate) async fn on_pre_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: PreTurnPayload = decode(input)?;
    if non_empty(payload.external_loop_service.as_deref()).is_some()
        || non_empty(payload.abort_reason.as_deref()).is_some()
    {
        return encode(&payload);
    }
    let Some(vendor) = state.vendors.get(payload.model_config.provider.trim()) else {
        return encode(&payload);
    };
    let descriptor = vendor.provider();
    if descriptor.capabilities.contains(&ProviderCapability::StayOnAccount) {
        let registered = call_json::<_, _, ListAccountProvidersRes>(
            host,
            ACCOUNTS_SERVICE,
            LIST_ACCOUNT_PROVIDERS,
            &Value::Null,
        )
        .await
        .is_ok_and(|res| res.providers.contains(&descriptor));
        if !registered {
            payload.abort_reason = Some(format!(
                "The Accounts registration for {} is missing or changed. Check Settings > Accounts before trying again.",
                descriptor.name
            ));
            return encode(&payload);
        }
    }
    payload.external_loop_service = Some(SERVICE.to_owned());
    encode(&payload)
}

pub(crate) async fn run_external_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: ExternalTurnReq,
) -> Result<ExternalTurnRes, HostError> {
    let input = TurnLaunchInput {
        session_id: &req.session_id,
        turn_id: req.turn_id,
        provider: &req.model_config.provider,
        model: &req.model_config.model,
        prompt: &req.prompt,
        account_id: req.model_config.account_id.as_deref(),
        system_prompt: req.system_prompt.as_deref().unwrap_or_default(),
    };
    let ctx = prepare_turn(state, host, input).await?;
    let vendor = vendor_for(state, &ctx.provider_id)?;
    let res = execute_external_prompt(state, host, &vendor, &ctx, (&req.session_id, &req.images)).await;
    if ctx.provider_id == crate::claude::PROVIDER_ID {
        crate::usage_sync::sync_claude_account(state, host, &ctx.account_id).await;
    }
    res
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
    let session_id = turn.0;
    ctx.managed.cancel_requested.store(false, Ordering::SeqCst);
    let guard = ctx.managed.enter_prompt();
    let acct_dir = state.account_dir(&ctx.provider_id, &ctx.account_id);
    let mut unlogged_context = ctx.context_messages.as_slice();
    for attempt in 0..=state.retry_delays.len() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut projection = TurnProjection::with_mcp(
            state.mcp_registry.reset_session_telemetry(session_id),
            Arc::clone(vendor),
        );
        let res = match submit_prompt(host, ctx, turn, tx, &mut unlogged_context).await {
            Ok(response) => drive_prompt(host, session_id, response, &mut rx, &mut projection).await,
            Err(err) => Err(err),
        };
        let completion_error = vendor.classify_completion(&projection.segment_text);
        if was_cancelled(ctx, &res) {
            drop(guard);
            if completion_error.is_none() {
                events::flush_partial_assistant(host, session_id, &projection).await?;
            }
            return Ok(ok_result("Stopped.".to_owned()));
        }
        match res {
            Ok(_) => {
                ctx.managed
                    .running_step
                    .store(projection.steps, Ordering::Relaxed);
                return Ok(match completion_error {
                    Some(message) => error_result("acp_turn_failed".to_owned(), message),
                    None => ok_result(projection.segment_text),
                });
            }
            Err(err) => {
                let now = host.now_secs();
                let kind = vendor.classify_error(&acct_dir, &ctx.managed.acp_session_id, &err, now);
                if matches!(kind, TurnErrorKind::Transient { .. })
                    && attempt < state.retry_delays.len()
                {
                    tokio::time::sleep(state.retry_delays[attempt]).await;
                    continue;
                }
                drop(guard);
                let (code, message) = classify_terminal_error(now, kind);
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

async fn submit_prompt<'a, H: Host + ?Sized>(
    host: &H,
    ctx: &'a TurnContext,
    (session_id, images): (&str, &[ImageAttachment]),
    updates: mpsc::UnboundedSender<Value>,
    unlogged_context: &mut &[String],
) -> Result<HostFuture<'a, Result<Value, HostError>>, HostError> {
    let response = ctx
        .managed
        .client
        .submit_prompt(
            &ctx.managed.acp_session_id,
            PromptInput {
                text: &ctx.effective_prompt,
                images,
            },
            updates,
        )
        .await?;
    let messages = std::mem::take(unlogged_context);
    if !messages.is_empty() {
        for text in messages {
            let _ = events::append_event(
                host,
                session_id,
                "context_message",
                json!({ "role": "user", "content": text }),
            )
            .await;
        }
        events::emit_ui_updated(host, session_id).await;
    }
    Ok(response)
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
