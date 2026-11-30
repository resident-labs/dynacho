use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_RECONCILE, VERSION};
use crate::reconcile;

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
struct DynaImagesGuestPlugin;

impl NachoPlugin for DynaImagesGuestPlugin {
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
        let _ = ctx.subscribe(dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED)?;
        let _ = ctx.subscribe(TOPIC_RECONCILE)?;
        let host = WasmHost { ctx };
        block_on(reconcile::schedule_reconcile(&host, 0));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(reconcile::cancel_timers(&host));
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
            &Gate::default(),
            caller.as_deref(),
            service,
            method,
            value,
        ))
        .map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        let _ = block_on(reconcile::on_event(&host, &Gate::default(), topic));
        Ok(())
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

nacho_sdk::export_plugin!(DynaImagesGuestPlugin);
