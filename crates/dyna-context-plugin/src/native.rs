use std::sync::Mutex;

use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_SYSTEM_PROMPT, VERSION,
};

pub struct DynaContextNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl DynaContextNativePlugin {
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
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.context is not mounted"))
    }
}

impl Default for DynaContextNativePlugin {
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
}

impl PluginInstance for DynaContextNativePlugin {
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
            let host = ContextHost { ctx: ctx.clone() };
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            api::register_tools(&host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = prev {
                let host = ContextHost { ctx };
                api::unregister_tools(&host).await;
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
        self.invoke_service_from(None, service, method, input)
    }

    fn invoke_service_from<'a>(
        &'a self,
        caller: Option<&'a str>,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self.context()?;
            if service == SERVICE {
                api::caller_policy().check_kernel(caller, method)?;
            }
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let output = api::dispatch(&host, caller, service, method, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_SYSTEM_PROMPT {
                return Ok(InterceptOutcome::Pass(data));
            }
            let ctx = self.context()?;
            let host = ContextHost { ctx };
            let value = request_json(&data)?;
            let output = api::on_system_prompt(&host, value)
                .await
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
