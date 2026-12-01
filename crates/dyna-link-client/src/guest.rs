use std::sync::Mutex;

use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api::{self, ClientConfig};
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROFILES_SERVICE, PROVIDES, REQUIRES, SERVICE, VERSION};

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
}

#[derive(Default)]
struct DynaRoomsClientGuest {
    config: Mutex<ClientConfig>,
}

impl DynaRoomsClientGuest {
    fn config(&self) -> ClientConfig {
        self.config
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}

impl NachoPlugin for DynaRoomsClientGuest {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount(&self, ctx: PluginCtx, config: Payload) -> Result<(), PluginError> {
        let parsed: ClientConfig = if config.body.is_empty() {
            ClientConfig::default()
        } else {
            config.parse_json()?
        };
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.provide_service(PROFILES_SERVICE)?;
        let _ = ctx.intercept(topics::AGENT_PRE_MODEL, 0)?;
        *self.config.lock().unwrap_or_else(|err| err.into_inner()) = parsed;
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
        match (service, method) {
            (SERVICE, "configure") => {
                let next: ClientConfig = input.parse_json()?;
                if !next.is_configured() {
                    return Err(PluginError::new(
                        "invalid_config",
                        "bridge_url and token are required",
                    ));
                }
                *self.config.lock().unwrap_or_else(|err| err.into_inner()) = next;
                Payload::json(&serde_json::json!({ "configured": true }))
            }
            (SERVICE, "invoke_tool") => {
                let req: InvokeToolReq = input.parse_json()?;
                let host = WasmHost { ctx };
                let res = block_on(api::invoke_tool(&host, &self.config(), req))
                    .map_err(plugin_error)?;
                Payload::json(&res)
            }
            (PROFILES_SERVICE, "complete") => {
                let req: CompleteReq = input.parse_json()?;
                let host = WasmHost { ctx };
                let res = block_on(api::complete(&host, &self.config(), req))
                    .map_err(plugin_error)?;
                Payload::json(&res)
            }
            _ => Err(PluginError::new(
                "unknown_method",
                format!("unsupported call {service}.{method}"),
            )),
        }
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        if topic != topics::AGENT_PRE_MODEL {
            return Ok(InterceptOutcome::Pass(data));
        }
        let Ok(payload) = data.parse_json::<PreModelPayload>() else {
            return Ok(InterceptOutcome::Pass(data));
        };
        let host = WasmHost { ctx };
        let updated = block_on(api::on_pre_model(&host, &self.config(), payload));
        Ok(InterceptOutcome::Pass(Payload::json(&updated)?))
    }
}

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaRoomsClientGuest);
