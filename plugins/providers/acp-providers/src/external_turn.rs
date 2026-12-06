use std::sync::Arc;
use std::sync::atomic::Ordering;

use dyna_accounts_contracts::{PromptDelivery, PromptOutcome, PromptRefusalReason};
use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes, PreTurnPayload};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::tools::CancelTurnReq;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::PromptInput;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::SERVICE;
use crate::session_binding;
use crate::turn::{
    AgentCliState, PrepareTurnError, TurnContext, TurnLaunchInput, classify_terminal_error,
    prepare_turn, vendor_for,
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
    let startup = state.supervisor.begin_startup(&req.session_id);
    let admission = crate::tool_admission::resolve(state, host, &req).await?;
    let input = TurnLaunchInput {
        session_id: &req.session_id,
        turn_id: req.turn_id,
        provider: &req.model_config.provider,
        model: &req.model_config.model,
        prompt: &req.prompt,
        system_prompt: req.system_prompt.as_deref().unwrap_or_default(),
        admission,
    };
    session_binding::record_prompt(
        host,
        &req.session_id,
        PromptDelivery::new(req.turn_id, PromptOutcome::Uncertain),
    )
    .await?;
    if startup.cancelled() {
        return Ok(ok_result("Stopped.".to_owned()));
    }
    let ctx = match prepare_turn(state, host, input, &startup).await {
        Ok(ctx) => ctx,
        Err(error) => return setup_failure(host, &req, error).await,
    };
    let vendor = vendor_for(state, &ctx.provider_id)?;
    let res = execute_external_prompt(state, host, &vendor, &ctx, &req).await;
    if ctx.provider_id == crate::claude::PROVIDER_ID {
        crate::usage_sync::sync_claude_account(state, host, &ctx.account_id).await;
    }
    res
}

async fn setup_failure<H: Host + ?Sized>(
    host: &H,
    req: &ExternalTurnReq,
    error: PrepareTurnError,
) -> Result<ExternalTurnRes, HostError> {
    let (err, refused) = match error {
        PrepareTurnError::Local(err) => (err, false),
        PrepareTurnError::Refused(err) => (err, true),
    };
    if err.code == "cancelled_before_start" {
        return Ok(ok_result("Stopped.".to_owned()));
    }
    let refusal_reason = match err.code.as_str() {
        "native_session_lost" => Some(PromptRefusalReason::NativeSessionLost),
        "model_switch_unsupported" => Some(PromptRefusalReason::ModelSwitchUnsupported),
        "same_native_id_returned" => Some(PromptRefusalReason::SameNativeIdReturned),
        _ => None,
    };
    let recorded = session_binding::record_prompt(
        host,
        &req.session_id,
        PromptDelivery {
            turn_id: req.turn_id,
            outcome: PromptOutcome::RefusedBeforePrompt,
            refusal_reason,
        },
    )
    .await;
    if refused && err.code == "account_restricted" {
        return Err(err);
    }
    recorded?;
    Err(err)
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

struct TelemetryTurnGuard<'a> {
    registry: &'a crate::mcp::McpRegistry,
    session_id: &'a str,
    telemetry: Option<Arc<crate::tool_telemetry::ToolTelemetry>>,
}

impl Drop for TelemetryTurnGuard<'_> {
    fn drop(&mut self) {
        if let Some(telemetry) = self.telemetry.take() {
            self.registry
                .clear_session_telemetry(self.session_id, &telemetry);
        }
    }
}

fn begin_turn_telemetry<'a>(
    state: &'a AgentCliState,
    vendor: &Arc<dyn AcpVendor>,
    ctx: &TurnContext,
    turn: &'a ExternalTurnReq,
) -> (TelemetryTurnGuard<'a>, TurnProjection) {
    let session_id = &turn.session_id;
    let active_model = ctx
        .managed
        .applied_model
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    let effective_model = if active_model.trim().is_empty() {
        turn.model_config.model.as_str()
    } else {
        active_model.as_str()
    };
    state.mcp_registry.set_mcp_tool_images_supported(
        session_id,
        vendor.supports_mcp_tool_images_for_model(effective_model),
    );
    let telemetry = state.mcp_registry.reset_session_telemetry(session_id);
    let guard = TelemetryTurnGuard {
        registry: &state.mcp_registry,
        session_id,
        telemetry: telemetry.clone(),
    };
    (guard, TurnProjection::with_mcp(telemetry, Arc::clone(vendor)))
}

async fn execute_external_prompt<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    ctx: &TurnContext,
    turn: &ExternalTurnReq,
) -> Result<ExternalTurnRes, HostError> {
    let session_id = &turn.session_id;
    let _guard = ctx.managed.enter_prompt();
    if ctx.managed.cancel_requested.swap(false, Ordering::SeqCst)
        || ctx.startup_cancelled.load(Ordering::SeqCst)
    {
        return Ok(ok_result("Stopped.".to_owned()));
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_telemetry_guard, mut projection) = begin_turn_telemetry(state, vendor, ctx, turn);
    let res = match submit_prompt(host, ctx, (session_id, &turn.images), tx).await {
        Ok(response) => {
            drive_prompt(
                host,
                (session_id, turn.turn_id),
                response,
                &mut rx,
                &mut projection,
            )
            .await
        }
        Err(err) => {
            if matches!(
                err.code.as_str(),
                "prompt_dropped" | "acp_encode" | "claude_encode"
            ) {
                session_binding::record_prompt(
                    host,
                    session_id,
                    PromptDelivery::new(turn.turn_id, PromptOutcome::PromptDropped),
                )
                .await?;
            }
            Err(err)
        }
    };
    let now = host.now_secs();
    let completion_error = vendor.classify_completion(&projection.segment_text, now);
    if was_cancelled(ctx, &res) {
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
            match completion_error {
                Some(kind) => Err(terminal_failure(now, kind)),
                None => Ok(ok_result(projection.segment_text)),
            }
        }
        Err(err) => Err(prompt_failure(state, vendor.as_ref(), ctx, now, err)),
    }
}

fn prompt_failure(
    state: &AgentCliState,
    vendor: &dyn AcpVendor,
    ctx: &TurnContext,
    now: i64,
    err: HostError,
) -> HostError {
    if !err.is_vendor_reply() {
        return HostError::new(
            "acp_turn_failed",
            crate::agy::errors::safe_message(&err.to_string()),
        );
    }
    let dir = state.account_dir(&ctx.provider_id, &ctx.account_id);
    terminal_failure(
        now,
        vendor.classify_error(&dir, &ctx.managed.acp_session_id, &err, now),
    )
}

fn terminal_failure(now: i64, kind: TurnErrorKind) -> HostError {
    let (code, message) = classify_terminal_error(now, kind);
    HostError::new(code, message)
}

async fn drive_prompt<H, F>(
    host: &H,
    turn: (&str, u64),
    prompt_fut: F,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    projection: &mut TurnProjection,
) -> Result<Value, HostError>
where
    H: Host + ?Sized,
    F: std::future::Future<Output = Result<Value, HostError>>,
{
    tokio::pin!(prompt_fut);
    let mut accepted = None;
    let result = loop {
        tokio::select! {
            res = &mut prompt_fut => break res,
            Some(update) = rx.recv() => {
                project_prompt_update(host, turn, &update, projection, &mut accepted).await;
            }
        }
    };
    while let Ok(update) = rx.try_recv() {
        project_prompt_update(host, turn, &update, projection, &mut accepted).await;
    }
    if let Some(saved) = accepted {
        saved?;
    } else if result.is_ok() {
        session_binding::record_prompt(
            host,
            turn.0,
            PromptDelivery::new(turn.1, PromptOutcome::Accepted),
        )
        .await?;
    }
    result
}

async fn project_prompt_update<H: Host + ?Sized>(
    host: &H,
    turn: (&str, u64),
    update: &Value,
    projection: &mut TurnProjection,
    accepted: &mut Option<Result<(), HostError>>,
) {
    let _ = events::project_update(host, turn.0, update, projection).await;
    if projection.prompt_accepted && accepted.is_none() {
        *accepted = Some(
            session_binding::record_prompt(
                host,
                turn.0,
                PromptDelivery::new(turn.1, PromptOutcome::Accepted),
            )
            .await,
        );
    }
}

async fn submit_prompt<'a, H: Host + ?Sized>(
    host: &H,
    ctx: &'a TurnContext,
    (session_id, images): (&str, &[ImageAttachment]),
    updates: mpsc::UnboundedSender<Value>,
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
    if !ctx.context_messages.is_empty() {
        for text in &ctx.context_messages {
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
    ExternalTurnRes { answer }
}
