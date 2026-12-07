use dyna_session_contracts::TOPIC_BOXED_REQUEST_STATUS;
use nacho_contracts::topics;
use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::integrations::schedule_tick;
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_APPROVAL_CHECK, TOPIC_APPROVAL_STATUS,
    TOPIC_SESSION_CLOSED, TOPIC_TICK, TOPIC_TRANSFERRED, VERSION,
};
use crate::pre_invoke;
use crate::tools;
use crate::ui;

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

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).map_err(host_error)?;
            Ok(())
        })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).map_err(host_error)?;
            response_json(&response)
        })
    }

    fn log(&self, level: &str, message: &str) {
        self.ctx.log(level, message);
    }
}

#[derive(Default)]
struct DynaOpsPlugin;

impl NachoPlugin for DynaOpsPlugin {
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
        let _ = ctx.intercept(topics::TOOLS_PRE_INVOKE, 50)?;
        let _ = ctx.intercept(TOPIC_APPROVAL_CHECK, 0)?;
        let _ = ctx.intercept(TOPIC_APPROVAL_STATUS, 0)?;
        let _ = ctx.intercept(TOPIC_BOXED_REQUEST_STATUS, 0)?;
        let _ = ctx.subscribe(TOPIC_TRANSFERRED)?;
        let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
        let _ = ctx.subscribe(TOPIC_TICK)?;
        let host = WasmHost { ctx };
        let _ = block_on(api::reconcile_indexes(&host));
        let _ = block_on(api::recover_interrupted(&host, &Gate));
        block_on(tools::register_tools(&host));
        block_on(ui::register_providers(&host));
        block_on(schedule_tick(&host));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(ui::unregister_providers(&host));
        block_on(tools::unregister_tools(&host));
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
        let meta = CallMeta {
            service,
            method,
        };
        let output = block_on(api::dispatch(&host, &Gate, meta, value)).map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, data: Payload) -> Result<(), PluginError> {
        let value = request_json(&data).unwrap_or(Value::Null);
        let host = WasmHost { ctx };
        block_on(api::on_event(&host, &Gate, topic, value));
        Ok(())
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        let host = WasmHost { ctx };
        let output = match topic {
            topics::TOOLS_PRE_INVOKE => {
                match block_on(pre_invoke::handle_pre_invoke(&host, &Gate, data.parse_json()?))
                    .map_err(plugin_error)?
                {
                    Some(halted) => return Ok(InterceptOutcome::Halt(Payload::json(&halted)?)),
                    None => return Ok(InterceptOutcome::Pass(data)),
                }
            }
            TOPIC_APPROVAL_CHECK => {
                let output = block_on(api::on_approval_check(&host, &Gate, request_json(&data)?))
                    .map_err(plugin_error)?;
                Payload::json(&output)?
            }
            TOPIC_APPROVAL_STATUS => {
                let output = block_on(api::on_approval_status(&host, &Gate, request_json(&data)?))
                    .map_err(plugin_error)?;
                Payload::json(&output)?
            }
            TOPIC_BOXED_REQUEST_STATUS => {
                let status = block_on(crate::boxed_request::status(&host, data.parse_json()?))
                    .map_err(plugin_error)?;
                Payload::json(&status)?
            }
            _ => return Ok(InterceptOutcome::Pass(data)),
        };
        Ok(InterceptOutcome::Halt(output))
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

nacho_sdk::export_plugin!(DynaOpsPlugin);
