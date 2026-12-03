use std::sync::Mutex;

use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api;
use crate::checkins;
use crate::host::{Gate, Host, HostError, HostFuture, block_on};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_CHECKINS_TICK, TOPIC_REQUEST, VERSION,
};
use crate::models::{CheckinTickReq, CheckinsConfig};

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
struct DynaResponsibilitiesGuest {
    cfg: Mutex<CheckinsConfig>,
}

impl NachoPlugin for DynaResponsibilitiesGuest {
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
        *self.cfg.lock().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.intercept(TOPIC_REQUEST, 0)?;
        let _ = ctx.subscribe(TOPIC_CHECKINS_TICK)?;
        block_on(checkins::schedule_tick(&cfg, &WasmHost { ctx }));
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        block_on(checkins::cancel_tick(&WasmHost { ctx }));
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
        let host = WasmHost { ctx };
        let cfg = self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let meta = api::CallMeta {
            service,
            method,
        };
        let res = block_on(api::dispatch(&host, &Gate, &cfg, meta, value)).map_err(plugin_error)?;
        Payload::json(&res)
    }

    fn on_event(&self, ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        if topic != TOPIC_CHECKINS_TICK {
            return Ok(());
        }
        let host = WasmHost { ctx };
        let cfg = self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let _ = block_on(checkins::run_tick(&cfg, &host, CheckinTickReq::default()));
        block_on(checkins::schedule_tick(&cfg, &host));
        Ok(())
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        if topic != TOPIC_REQUEST {
            return Ok(InterceptOutcome::Pass(data));
        }
        let value = if data.body.is_empty() {
            Value::Null
        } else {
            data.parse_json()?
        };
        let host = WasmHost { ctx };
        let res = block_on(api::on_request(&host, &Gate, value)).map_err(plugin_error)?;
        Ok(InterceptOutcome::Halt(Payload::json(&res)?))
    }
}

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaResponsibilitiesGuest);
