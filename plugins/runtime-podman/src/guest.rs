use nacho_contracts::topics;
use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::attachments;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_STAGE_FROM_SESSION, TOPIC_SWEEP, VERSION,
};
use crate::sweep;

#[derive(Clone, Copy)]
struct WasmHost {
    ctx: PluginCtx,
}

#[derive(Default)]
struct RuntimePodmanPlugin;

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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let _ = ctx.emit_json(topic, &data).map_err(host_error)?;
            Ok(())
        })
    }

    fn log(&self, level: &str, message: &str) {
        self.ctx.log(level, message);
    }
}

impl NachoPlugin for RuntimePodmanPlugin {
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
        let _ = ctx.subscribe(TOPIC_SWEEP)?;
        let _ = ctx.intercept(TOPIC_STAGE_FROM_SESSION, 0)?;
        let _ = ctx.intercept(topics::AGENT_PRE_MODEL, 50)?;
        let host = WasmHost { ctx };
        block_on(api::mount(&host, &Gate)).map_err(plugin_error)
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(api::unmount(&host)).map_err(plugin_error)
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
        let meta = api::CallMeta {
            service,
            method,
        };
        let output = block_on(api::dispatch(&host, &Gate, meta, value)).map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(sweep::on_event(&host, &Gate, topic));
        Ok(())
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        let host = WasmHost { ctx };
        let out = match topic {
            TOPIC_STAGE_FROM_SESSION => {
                let value = request_json(&data)?;
                block_on(attachments::intercept_stage_from_session(&host, &Gate, value))
                    .map_err(plugin_error)?
            }
            topics::AGENT_PRE_MODEL => {
                let value = request_json(&data)?;
                block_on(attachments::intercept_pre_model(&host, value)).map_err(plugin_error)?
            }
            _ => return Ok(InterceptOutcome::Pass(data)),
        };
        Ok(InterceptOutcome::Pass(Payload::json(&out)?))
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

nacho_sdk::export_plugin!(RuntimePodmanPlugin);
