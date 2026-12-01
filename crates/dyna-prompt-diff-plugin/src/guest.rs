use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{
    ID, PRE_MODEL_PRIORITY, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY, TOPIC_LINK_READY,
    TOPIC_PRE_MODEL, TOPIC_SYSTEM_PROMPT, VERSION,
};
use crate::{api, handler, link};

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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let response = ctx.emit_json(topic, &data).map_err(host_error)?;
            response_json(&response)
        })
    }
}

#[derive(Default)]
struct DynaPromptDiffGuestPlugin;

impl NachoPlugin for DynaPromptDiffGuestPlugin {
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
        let _ = ctx.intercept(TOPIC_PRE_MODEL, PRE_MODEL_PRIORITY)?;
        let _ = ctx.subscribe(TOPIC_LINK_READY)?;
        let _ = block_on(link::register_allowlist(&WasmHost { ctx }));
        Ok(())
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        if topic != TOPIC_LINK_READY {
            return Ok(());
        }
        let _ = block_on(link::register_allowlist(&WasmHost { ctx }));
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        let value = request_json(&input)?;
        let host = WasmHost { ctx };
        let output =
            block_on(api::dispatch(&host, service, method, value)).map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        let value = request_json(&data)?;
        let host = WasmHost { ctx };
        let output = match topic {
            TOPIC_SYSTEM_PROMPT => block_on(handler::on_system_prompt(&host, value)),
            TOPIC_PRE_MODEL => block_on(handler::on_pre_model(&host, value)),
            _ => return Ok(InterceptOutcome::Pass(data)),
        }
        .map_err(plugin_error)?;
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

nacho_sdk::export_plugin!(DynaPromptDiffGuestPlugin);
