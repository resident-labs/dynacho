use std::sync::Mutex;

use dyna_session_contracts::TOPIC_BOXED_REQUEST_STATUS;
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::integrations::{cancel_tick, schedule_tick};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_APPROVAL_CHECK, TOPIC_APPROVAL_STATUS,
    TOPIC_SESSION_CLOSED, TOPIC_TICK, TOPIC_TRANSFERRED, VERSION,
};
use crate::pre_invoke;
use crate::tools;
use crate::ui;

pub struct DynaOpsNativePlugin {
    ctx: Mutex<Option<Context>>,
    gate: Gate,
}

impl DynaOpsNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            gate: Gate::default(),
        }
    }

    fn mounted_ctx(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.ops plugin is not mounted"))
    }
}

impl Default for DynaOpsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct ContextHost {
    ctx: Context,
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

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>> {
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

    fn log(&self, level: &str, message: &str) {
        eprintln!("[{ID}][{level}] {message}");
    }
}

impl PluginInstance for DynaOpsNativePlugin {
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
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.intercept(topics::TOOLS_PRE_INVOKE, 50)?;
            let _ = ctx.intercept(TOPIC_APPROVAL_CHECK, 0)?;
            let _ = ctx.intercept(TOPIC_APPROVAL_STATUS, 0)?;
            let _ = ctx.intercept(TOPIC_BOXED_REQUEST_STATUS, 0)?;
            let _ = ctx.subscribe(TOPIC_TRANSFERRED)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(TOPIC_TICK)?;
            let host = ContextHost { ctx: ctx.clone() };
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            let _ = api::reconcile_indexes(&host).await;
            let _ = api::recover_interrupted(&host, &self.gate).await;
            tools::register_tools(&host).await;
            ui::register_providers(&host).await;
            schedule_tick(&host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self.ctx.lock().unwrap_or_else(|err| err.into_inner()).take();
            if let Some(ctx) = prev {
                let host = ContextHost { ctx };
                ui::unregister_providers(&host).await;
                tools::unregister_tools(&host).await;
                cancel_tick(&host).await;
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
            let ctx = self.mounted_ctx()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = CallMeta {
                service,
                method,
            };
            let output = api::dispatch(&host, &self.gate, meta, value)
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
            let Ok(ctx) = self.mounted_ctx() else {
                return Ok(());
            };
            let value = request_json(&data).unwrap_or(Value::Null);
            let host = ContextHost { ctx };
            api::on_event(&host, &self.gate, topic, value).await;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let host = ContextHost {
                ctx: self.mounted_ctx()?,
            };
            let output = match topic {
                topics::TOOLS_PRE_INVOKE => {
                    match pre_invoke::handle_pre_invoke(&host, &self.gate, data.parse_json()?)
                        .await
                        .map_err(kernel_error)?
                    {
                        Some(halted) => return Ok(InterceptOutcome::Halt(Payload::json(&halted)?)),
                        None => return Ok(InterceptOutcome::Pass(data)),
                    }
                }
                TOPIC_APPROVAL_CHECK => {
                    let output = api::on_approval_check(&host, &self.gate, request_json(&data)?)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&output)?
                }
                TOPIC_APPROVAL_STATUS => {
                    let output = api::on_approval_status(&host, &self.gate, request_json(&data)?)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&output)?
                }
                TOPIC_BOXED_REQUEST_STATUS => {
                    let status = crate::boxed_request::status(&host, data.parse_json()?)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&status)?
                }
                _ => return Ok(InterceptOutcome::Pass(data)),
            };
            Ok(InterceptOutcome::Halt(output))
        })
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
