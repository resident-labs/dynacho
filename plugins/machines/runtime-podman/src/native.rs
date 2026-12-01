use std::sync::Mutex;

use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api;
use crate::attachments;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_STAGE_FROM_SESSION, TOPIC_SWEEP, VERSION,
};
use crate::sweep;

pub struct RuntimePodmanNativePlugin {
    ctx: Mutex<Option<Context>>,
    gate: Gate,
}

impl RuntimePodmanNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            gate: Gate::default(),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "runtime-podman plugin is not mounted")
            })
    }
}

impl Default for RuntimePodmanNativePlugin {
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
        })
    }

    fn log(&self, level: &str, message: &str) {
        eprintln!("[{ID}][{level}] {message}");
    }

    fn spawn_box_stats(&self, record: api::BoxRecord, key: String) -> bool {
        let host = ContextHost {
            ctx: self.ctx.clone(),
        };
        tokio::spawn(async move {
            crate::stats::refresh_background(&host, &record, key).await;
        });
        true
    }
}

impl PluginInstance for RuntimePodmanNativePlugin {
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
            let _ = ctx.subscribe(TOPIC_SWEEP)?;
            let _ = ctx.intercept(TOPIC_STAGE_FROM_SESSION, 0)?;
            let _ = ctx.intercept(topics::AGENT_PRE_MODEL, 50)?;
            let host = ContextHost { ctx: ctx.clone() };
            api::mount(&host, &self.gate).await.map_err(kernel_error)?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = ctx {
                let host = ContextHost { ctx };
                let _ = api::unmount(&host).await;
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
            let ctx = self.context()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = api::CallMeta {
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
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let Ok(ctx) = self.context() else {
                return Ok(());
            };
            let host = ContextHost { ctx };
            sweep::on_event(&host, &self.gate, topic).await;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let ctx = self.context()?;
            let host = ContextHost { ctx };
            let out = match topic {
                TOPIC_STAGE_FROM_SESSION => {
                    let value = request_json(&data)?;
                    attachments::intercept_stage_from_session(&host, &self.gate, value)
                        .await
                        .map_err(kernel_error)?
                }
                topics::AGENT_PRE_MODEL => {
                    let value = request_json(&data)?;
                    attachments::intercept_pre_model(&host, value)
                        .await
                        .map_err(kernel_error)?
                }
                _ => return Ok(InterceptOutcome::Pass(data)),
            };
            Ok(InterceptOutcome::Pass(Payload::json(&out)?))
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
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
