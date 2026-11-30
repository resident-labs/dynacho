use std::sync::Mutex;

use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_TICK, VERSION};
use crate::models::{CheckinsConfig, TickReq};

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
struct DynaCheckinsPlugin {
    cfg: Mutex<CheckinsConfig>,
}

impl DynaCheckinsPlugin {
    fn config(&self) -> CheckinsConfig {
        self.cfg
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}

impl NachoPlugin for DynaCheckinsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount(&self, ctx: PluginCtx, config: Payload) -> Result<(), PluginError> {
        let cfg: CheckinsConfig = if config.body.is_empty() {
            CheckinsConfig::default()
        } else {
            config.parse_json().unwrap_or_default()
        };
        *self.cfg.lock().unwrap_or_else(|err| err.into_inner()) = cfg.clone();
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.subscribe(TOPIC_TICK)?;
        let host = WasmHost { ctx };
        block_on(api::schedule_tick(&cfg, &host));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let host = WasmHost { ctx };
        block_on(api::cancel_tick(&host));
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
        let caller = ctx.caller_id();
        let meta = CallMeta {
            caller: caller.as_deref(),
            service,
            method,
        };
        let cfg = self.config();
        let output = block_on(api::dispatch(&cfg, &host, meta, value)).map_err(plugin_error)?;
        Payload::json(&output)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        if topic != TOPIC_TICK {
            return Ok(());
        }
        let host = WasmHost { ctx };
        let cfg = self.config();
        let _ = block_on(api::run_tick(&cfg, &host, TickReq::default()));
        block_on(api::schedule_tick(&cfg, &host));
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

nacho_sdk::export_plugin!(DynaCheckinsPlugin);
