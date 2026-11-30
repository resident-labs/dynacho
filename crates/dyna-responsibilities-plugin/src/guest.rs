use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};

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
            if response.body.is_empty() {
                return Ok(Value::Null);
            }
            response.parse_json().map_err(host_error)
        })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).map_err(host_error)?;
            if response.body.is_empty() {
                return Ok(None);
            }
            let value = response.parse_json().map_err(host_error)?;
            Ok(Some(value))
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

    fn log(&self, level: &str, message: &str) {
        self.ctx.log(level, message);
    }
}

#[derive(Default)]
struct DynaResponsibilitiesGuest;

impl NachoPlugin for DynaResponsibilitiesGuest {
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
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        let value = if input.body.is_empty() {
            Value::Null
        } else {
            input.parse_json()?
        };
        let caller = ctx.caller_id();
        let host = WasmHost { ctx };
        let meta = api::CallMeta {
            caller: caller.as_deref(),
            service,
            method,
        };
        let res = block_on(api::dispatch(&host, &Gate, meta, value)).map_err(plugin_error)?;
        Payload::json(&res)
    }
}

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaResponsibilitiesGuest);
