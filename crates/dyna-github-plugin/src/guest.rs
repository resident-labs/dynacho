use std::sync::Arc;

use nacho_contracts::topics;
use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::integrations::{cancel_timers, schedule_tick};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TICK_INTERVAL_MS, TOPIC_TICK, TOPIC_TRANSFERRED, VERSION,
};
use crate::ops::{PluginState, reconcile_room_watches};

#[derive(Clone, Copy)]
struct WasmHost {
    ctx: PluginCtx,
}

impl Host for WasmHost {
    fn gate(&self) -> &Gate {
        &Gate
    }

    fn log(&self, level: &str, message: &str) {
        self.ctx.log(level, message);
    }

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
struct DynaGithubGuestPlugin {
    state: PluginState,
}

impl NachoPlugin for DynaGithubGuestPlugin {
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
        let _ = ctx.subscribe(topics::GITHUB_UPDATED)?;
        let _ = ctx.subscribe(TOPIC_TRANSFERRED)?;
        let _ = ctx.subscribe(TOPIC_TICK)?;
        let host = WasmHost { ctx };
        block_on(schedule_tick(&host, TICK_INTERVAL_MS));
        block_on(reconcile_room_watches(&host));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(cancel_timers(&host));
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
        let host: Arc<dyn Host> = Arc::new(WasmHost { ctx });
        let output = block_on(api::dispatch(
            &self.state,
            host,
            caller.as_deref(),
            (service, method),
            value,
        ))
        .map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, data: Payload) -> Result<(), PluginError> {
        let host: Arc<dyn Host> = Arc::new(WasmHost { ctx });
        let value = request_json(&data).unwrap_or(Value::Null);
        let _ = block_on(api::on_event(&self.state, host, topic, value));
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

nacho_sdk::export_plugin!(DynaGithubGuestPlugin);
