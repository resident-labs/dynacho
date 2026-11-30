use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_SYSTEM_PROMPT, VERSION,
};

#[derive(Clone, Copy)]
struct WasmHost {
    ctx: PluginCtx,
}

impl Host for WasmHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .map_err(host_error)?;
            response_json(&response)
        })
    }
}

#[derive(Default)]
struct DynaContextGuestPlugin;

impl NachoPlugin for DynaContextGuestPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.intercept(TOPIC_SYSTEM_PROMPT, SYSTEM_PROMPT_PRIORITY)?;
        let host = WasmHost { ctx };
        block_on(api::register_tools(&host));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(api::unregister_tools(&host));
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        if service == SERVICE {
            dyna_caller::check_sdk(&api::caller_policy(), method, ctx)?;
        }
        let caller = ctx.caller_id();
        let value = request_json(&input)?;
        let host = WasmHost { ctx };
        let output = block_on(api::dispatch(
            &host,
            caller.as_deref(),
            service,
            method,
            value,
        ))
        .map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        if topic != TOPIC_SYSTEM_PROMPT {
            return Ok(InterceptOutcome::Pass(data));
        }
        let value = request_json(&data)?;
        let host = WasmHost { ctx };
        let output = block_on(api::on_system_prompt(&host, value)).map_err(plugin_error)?;
        Ok(InterceptOutcome::Pass(Payload::json(&output)?))
    }
}

fn request_json(payload: &Payload) -> Result<Value, PluginError> {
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

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaContextGuestPlugin);
