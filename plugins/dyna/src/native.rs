use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::TOPIC_ACCOUNT_SWITCH;
use dyna_session_contracts::{
    AcpToolAdmission, BoxedToolCall, ComputeReady, JobWait, TOPIC_ACP_TOOL_ADMISSION,
    TOPIC_BOXED_TOOL_CALL, TOPIC_COMPUTE_READY, TOPIC_JOB_WAIT, TOPIC_PROMPT_UPDATED,
};
use nacho_contracts::agent::{PreModelPayload, PreTurnPayload};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::account_switch;
use crate::api::{self, CallMeta, RoomsState};
use crate::attachments::ComputeExportTransfer;
use crate::commands;
use crate::host::{Host, HostError, HostFuture};
use crate::hydrate::ComputeHydrateTransfer;
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_OPS_CLASSIFY, TOPIC_ROOMS_BATCH, TOPIC_ROOMS_TICK,
    TOPIC_SESSION_CLOSED, VERSION,
};
use crate::models::RoomsConfig;
use crate::pre_model;
use crate::tools;
use crate::wake;

struct MountedState {
    ctx: Context,
    state: Arc<RoomsState>,
}

pub struct DynaRoomsNativePlugin {
    mounted: Mutex<Option<MountedState>>,
    attachment_transfer: Option<Arc<dyn crate::AttachmentTransfer>>,
    compute_export: Option<Arc<dyn ComputeExportTransfer>>,
    compute_hydrate: Option<Arc<dyn ComputeHydrateTransfer>>,
    github_tool_defs: Vec<ToolDef>,
}

impl DynaRoomsNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
            attachment_transfer: None,
            compute_export: None,
            compute_hydrate: None,
            github_tool_defs: Vec::new(),
        }
    }

    pub fn with_attachment_transfer(mut self, transfer: Arc<dyn crate::AttachmentTransfer>) -> Self {
        self.attachment_transfer = Some(transfer);
        self
    }

    fn attachment_host(&self) -> Result<ContextHost, KernelError> {
        let (ctx, state) = self.mounted_pair()?;
        Ok(ContextHost { ctx, state })
    }

    pub async fn offer_attachment_path(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<Option<String>, KernelError> {
        let host = self.attachment_host()?;
        crate::attachment_delivery::offer(&host.state, &host, session_id, id)
            .await
            .map_err(kernel_error)
    }

    pub async fn pending_attachment_batch(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::AttachmentBatch>, KernelError> {
        let host = self.attachment_host()?;
        crate::attachment_delivery::snapshot(&host.state, &host, session_id)
            .await
            .map_err(kernel_error)
    }

    pub async fn stage_attachment_batch(
        &self,
        batch: crate::AttachmentBatch,
        admitted: &ComputeReady,
    ) -> Result<(), KernelError> {
        let host = self.attachment_host()?;
        crate::attachment_delivery::stage(&host.state, &host, batch, admitted)
            .await
            .map_err(kernel_error)
    }

    pub fn with_compute_export(mut self, transfer: Arc<dyn ComputeExportTransfer>) -> Self {
        self.compute_export = Some(transfer);
        self
    }

    pub fn with_compute_hydrate(mut self, transfer: Arc<dyn ComputeHydrateTransfer>) -> Self {
        self.compute_hydrate = Some(transfer);
        self
    }

    pub fn with_github_tool_defs(mut self, defs: Vec<ToolDef>) -> Self {
        self.github_tool_defs = defs;
        self
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<RoomsState>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.state)))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.rooms plugin is not mounted"))
    }
}

impl Default for DynaRoomsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct ContextHost {
    ctx: Context,
    state: Arc<RoomsState>,
}

impl Host for ContextHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            response_json(&response)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
        })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }

    fn spawn_wake(&self, room_id: String, session_id: String) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let host = self.clone();
        handle.spawn(async move {
            let _ = wake::wake_session(&host.state, &host, &room_id, &session_id).await;
        });
    }
}

impl PluginInstance for DynaRoomsNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let cfg: RoomsConfig = if config.body.is_empty() {
                RoomsConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.provide_service(dyna_session_contracts::SESSION_INBOX)?;
            let _ = ctx.provide_service(dyna_session_contracts::SESSION_TREE)?;
            let _ = ctx.intercept(topics::AGENT_PRE_MODEL, 0)?;
            let _ = ctx.intercept(topics::AGENT_PRE_TURN, 0)?;
            let _ = ctx.intercept(topics::AGENT_SYSTEM_PROMPT, 0)?;
            let _ = ctx.intercept(TOPIC_JOB_WAIT, 0)?;
            let _ = ctx.intercept(TOPIC_ACP_TOOL_ADMISSION, 0)?;
            let _ = ctx.intercept(TOPIC_BOXED_TOOL_CALL, 0)?;
            let _ = ctx.intercept(TOPIC_COMPUTE_READY, 0)?;
            let _ = ctx.intercept(TOPIC_OPS_CLASSIFY, 0)?;
            let _ = ctx.subscribe(TOPIC_ROOMS_TICK)?;
            let _ = ctx.subscribe(TOPIC_ROOMS_BATCH)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(TOPIC_ACCOUNT_SWITCH)?;
            let _ = ctx.subscribe(topics::UI_UPDATED)?;
            let _ = ctx.subscribe(topics::AGENT_POST_COMPACT)?;
            let _ = ctx.subscribe(TOPIC_PROMPT_UPDATED)?;
            let state = Arc::new(
                RoomsState::new(cfg)
                    .with_attachment_transfer(self.attachment_transfer.clone())
                    .with_compute_export(self.compute_export.clone())
                    .with_compute_hydrate(self.compute_hydrate.clone()),
            );
            let host = Arc::new(ContextHost {
                ctx: ctx.clone(),
                state: Arc::clone(&state),
            });
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedState {
                ctx,
                state: Arc::clone(&state),
            });
            tools::register_tools(&*host, &self.github_tool_defs).await;
            commands::register(&*host).await;
            crate::room_settings::migrate_legacy_repos(&state, &*host)
                .await
                .map_err(kernel_error)?;
            let _ = wake::reconcile_startup(&state, &*host).await;
            state.timers.schedule_tick(&*host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
            if let Some(mounted) = prev {
                let host = ContextHost {
                    ctx: mounted.ctx,
                    state: mounted.state,
                };
                host.state.timers.stop(&host).await;
                tools::unregister_tools(&host).await;
                commands::unregister(&host).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let (ctx, state) = self.mounted_pair()?;
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
            let value = request_json(&input)?;
            let meta = CallMeta { service, method };
            let output = api::dispatch(&state, &host, meta, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let interested = matches!(
                topic,
                TOPIC_ROOMS_TICK
                    | TOPIC_ROOMS_BATCH
                    | TOPIC_SESSION_CLOSED
                    | TOPIC_ACCOUNT_SWITCH
                    | topics::UI_UPDATED
                    | topics::AGENT_POST_COMPACT
                    | TOPIC_PROMPT_UPDATED
            );
            if !interested {
                return Ok(());
            }
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
            match topic {
                TOPIC_ACCOUNT_SWITCH => {
                    if let Ok(event) = data.parse_json() {
                        let _ = account_switch::on_account_switch(&state, &host, event).await;
                    }
                }
                topics::AGENT_POST_COMPACT => {
                    if let Ok(value) = data.parse_json::<Value>() {
                        let _ = crate::compaction::on_post_compact(&state, &host, value).await;
                    }
                }
                TOPIC_PROMPT_UPDATED => {
                    if let Ok(value) = data.parse_json::<Value>() {
                        let _ = crate::compaction::on_prompt_updated(&state, &host, value).await;
                    }
                }
                TOPIC_SESSION_CLOSED => {
                    if let Ok(value) = data.parse_json::<Value>() {
                        let _ = account_switch::on_session_closed(&host, value).await;
                    }
                }
                TOPIC_ROOMS_BATCH => {
                    if let Ok(value) = data.parse_json() {
                        state.timers.on_batch(&host, value).await;
                    }
                }
                topics::UI_UPDATED => {
                    if let Ok(value) = data.parse_json() {
                        crate::closed_turn::cancel_starting_turn(&host, &value).await;
                    }
                }
                _ => {
                    wake::on_tick(&state, &host).await;
                }
            }
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_BOXED_TOOL_CALL {
                let mut call: BoxedToolCall = data.parse_json()?;
                if call.tool_name == "post" && call.arguments["end_turn"].as_bool() == Some(true) {
                    call.denial = Some("post cannot end the enclosing script's turn".to_owned());
                    return Ok(InterceptOutcome::Halt(Payload::json(&call)?));
                }
                return Ok(InterceptOutcome::Pass(data));
            }
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
            dispatch_mounted_intercept(&state, &host, topic, data).await
        })
    }
}

async fn dispatch_mounted_intercept(
    state: &RoomsState,
    host: &ContextHost,
    topic: &str,
    data: Payload,
) -> Result<InterceptOutcome, KernelError> {
    if topic == TOPIC_ACP_TOOL_ADMISSION {
        let mut admission: AcpToolAdmission = data.parse_json()?;
        admission.selection = crate::acp_admission::read(state, host, &admission)
            .await
            .map_err(kernel_error)?;
        return Ok(InterceptOutcome::Halt(Payload::json(&admission)?));
    }
    if topic == TOPIC_JOB_WAIT {
        let mut event: JobWait = data.parse_json()?;
        event.waiting = crate::job_wait::on_wait(state, host, &event)
            .await
            .map_err(kernel_error)?;
        return Ok(InterceptOutcome::Halt(Payload::json(&event)?));
    }
    if topic == TOPIC_COMPUTE_READY {
        let ready: ComputeReady = data.parse_json()?;
        crate::hydrate::on_compute_ready(state, host, &ready)
            .await
            .map_err(kernel_error)?;
        return Ok(InterceptOutcome::Pass(data));
    }
    if topic == TOPIC_OPS_CLASSIFY {
        return crate::ops_policy::classify(state, host, data).await;
    }
    if topic == topics::AGENT_PRE_TURN {
        let mut payload: PreTurnPayload = data.parse_json()?;
        if crate::closed_turn::is_closed_room_session(host, &payload.session_id).await {
            payload.abort_reason = Some("session closed".to_owned());
            return Ok(InterceptOutcome::Halt(Payload::json(&payload)?));
        }
        return Ok(InterceptOutcome::Pass(data));
    }
    if topic == topics::AGENT_SYSTEM_PROMPT {
        let Ok(value) = data.parse_json::<Value>() else {
            return Ok(InterceptOutcome::Pass(data));
        };
        return match crate::workspace::on_system_prompt(host, value).await {
            Ok(updated) => Ok(InterceptOutcome::Pass(Payload::json(&updated)?)),
            Err(_) => Ok(InterceptOutcome::Pass(data)),
        };
    }
    if topic != topics::AGENT_PRE_MODEL {
        return Ok(InterceptOutcome::Pass(data));
    }
    let Ok(payload) = data.parse_json::<PreModelPayload>() else {
        return Ok(InterceptOutcome::Pass(data));
    };
    match pre_model::on_pre_model_local(state, host, payload).await {
        Ok(updated) => Ok(InterceptOutcome::Pass(Payload::json(&updated)?)),
        Err(_) => Ok(InterceptOutcome::Pass(data)),
    }
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json()
}

fn response_json(payload: &Payload) -> Result<Value, HostError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json().map_err(host_error)
}

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::ServiceNotFound(svc) => {
            HostError::new("service_not_found", format!("service '{svc}' not found"))
        }
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
