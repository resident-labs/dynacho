use std::sync::Mutex;

use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PRE_MODEL_PRIORITY, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_LINK_READY,
    TOPIC_PRE_MODEL, TOPIC_SYSTEM_PROMPT, VERSION,
};
use crate::{api, handler, link};

pub struct DynaPromptDiffNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl DynaPromptDiffNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.prompt-diff is not mounted"))
    }
}

impl Default for DynaPromptDiffNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct PromptDiffHost {
    ctx: Context,
}

impl Host for PromptDiffHost {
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
}

impl PluginInstance for DynaPromptDiffNativePlugin {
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
            let _ = ctx.intercept(TOPIC_SYSTEM_PROMPT, SYSTEM_PROMPT_PRIORITY)?;
            let _ = ctx.intercept(TOPIC_PRE_MODEL, PRE_MODEL_PRIORITY)?;
            let _ = ctx.subscribe(TOPIC_LINK_READY)?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx.clone());
            let _ = link::register_allowlist(&PromptDiffHost { ctx }).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = None;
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
            let host = PromptDiffHost { ctx };
            let value = request_json(&input)?;
            let output = api::dispatch(&host, service, method, value)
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
            if topic != TOPIC_LINK_READY {
                return Ok(());
            }
            let host = PromptDiffHost {
                ctx: self.context()?,
            };
            let _ = link::register_allowlist(&host).await;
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
            let host = PromptDiffHost { ctx };
            let value = request_json(&data)?;
            let output = match topic {
                TOPIC_SYSTEM_PROMPT => handler::on_system_prompt(&host, value).await,
                TOPIC_PRE_MODEL => handler::on_pre_model(&host, value).await,
                _ => return Ok(InterceptOutcome::Pass(data)),
            }
            .map_err(kernel_error)?;
            Ok(InterceptOutcome::Pass(Payload::json(&output)?))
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
    HostError::new("kernel", error.to_string())
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
