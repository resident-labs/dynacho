use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api::{self, CallMeta, UiState};
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).map_err(host_error)?;
            Ok(())
        })
    }
}

#[derive(Default)]
struct DynaRoomsUiPlugin {
    state: UiState,
}

impl NachoPlugin for DynaRoomsUiPlugin {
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
        block_on(ui::register_providers(&WasmHost { ctx }));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        self.state.clear();
        block_on(ui::unregister_providers(&WasmHost { ctx }));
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
        let meta = CallMeta { service, method };
        let output =
            block_on(api::dispatch(&self.state, &host, meta, value)).map_err(plugin_error)?;
        Payload::json(&output)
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

nacho_sdk::export_plugin!(DynaRoomsUiPlugin);
