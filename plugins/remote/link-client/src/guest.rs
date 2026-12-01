use std::sync::Mutex;

use nacho_contracts::agent::{PreModelPayload, SystemPromptPayload};
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::api::{self, ClientConfig, LinkForwardReq, LinkRoutes};
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{
    ID, PRE_MODEL_PRIORITY, PROFILES_SERVICE, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY,
    VERSION,
};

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

#[derive(Clone, Default)]
struct ClientState {
    config: ClientConfig,
    routes: LinkRoutes,
}

#[derive(Default)]
struct DynaLinkClientGuest {
    state: Mutex<ClientState>,
}

impl DynaLinkClientGuest {
    fn with_state<R>(&self, read: impl FnOnce(&ClientState) -> R) -> R {
        read(&self.state.lock().unwrap_or_else(|err| err.into_inner()))
    }

    fn connect(&self, host: WasmHost, config: ClientConfig) -> Result<(), PluginError> {
        let routes = block_on(api::fetch_routes(&host, &config)).map_err(plugin_error)?;
        block_on(api::register_tools(&host, &routes));
        *self.state.lock().unwrap_or_else(|err| err.into_inner()) = ClientState { config, routes };
        Ok(())
    }
}

impl NachoPlugin for DynaLinkClientGuest {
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
        let _ = ctx.intercept(topics::AGENT_PRE_MODEL, PRE_MODEL_PRIORITY)?;
        let _ = ctx.intercept(topics::AGENT_SYSTEM_PROMPT, SYSTEM_PROMPT_PRIORITY)?;
        if parsed.is_configured() {
            return self.connect(WasmHost { ctx }, parsed);
        }
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        block_on(api::unregister_tools(&WasmHost { ctx }));
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        let host = WasmHost { ctx };
        match (service, method) {
            (SERVICE, "configure") => {
                let next: ClientConfig = input.parse_json()?;
                if !next.is_configured() {
                    return Err(PluginError::new(
                        "invalid_config",
                        "bridge_url and token are required",
                    ));
                }
                self.connect(host, next)?;
                Payload::json(&serde_json::json!({ "configured": true }))
            }
            (SERVICE, "invoke_tool") => {
                let req: InvokeToolReq = input.parse_json()?;
                let res = self
                    .with_state(|state| {
                        block_on(api::invoke_tool(&host, &state.config, &state.routes, req))
                    })
                    .map_err(plugin_error)?;
                Payload::json(&res)
            }
            (SERVICE, "call") => {
                let req: LinkForwardReq = input.parse_json()?;
                let res = self
                    .with_state(|state| block_on(api::call(&host, &state.config, req)))
                    .map_err(plugin_error)?;
                Payload::json(&res)
            }
            (PROFILES_SERVICE, "complete") => {
                let req: CompleteReq = input.parse_json()?;
                let res = self
                    .with_state(|state| block_on(api::complete(&host, &state.config, req)))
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
        let host = WasmHost { ctx };
        let outcome = match topic {
            topics::AGENT_PRE_MODEL => {
                let Ok(payload) = data.parse_json::<PreModelPayload>() else {
                    return Ok(InterceptOutcome::Pass(data));
                };
                let updated = self.with_state(|state| {
                    block_on(api::on_pre_model(&host, &state.config, payload))
                });
                InterceptOutcome::Pass(Payload::json(&updated)?)
            }
            topics::AGENT_SYSTEM_PROMPT => {
                let payload = data.parse_json::<SystemPromptPayload>()?;
                let merged = match self.with_state(|state| {
                    block_on(api::on_system_prompt(&host, &state.config, payload))
                }) {
                    Ok(merged) => merged,
                    Err(err) => {
                        eprintln!(
                            "[{ID}][warn] the host's prompt did not arrive: {}: {}",
                            err.code, err.message
                        );
                        return Err(plugin_error(err));
                    }
                };
                InterceptOutcome::Pass(Payload::json(&merged)?)
            }
            _ => InterceptOutcome::Pass(data),
        };
        Ok(outcome)
    }
}

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(DynaLinkClientGuest);
