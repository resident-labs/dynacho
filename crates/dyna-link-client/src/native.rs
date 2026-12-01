use std::sync::Mutex;

use nacho_contracts::agent::{PreModelPayload, SystemPromptPayload};
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api::{self, ClientConfig, LinkForwardReq, LinkRoutes};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PRE_MODEL_PRIORITY, PROFILES_SERVICE, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY,
    VERSION,
};

struct MountedClient {
    ctx: Context,
    config: ClientConfig,
    routes: LinkRoutes,
}

pub struct DynaLinkClientPlugin {
    mounted: Mutex<Option<MountedClient>>,
}

impl DynaLinkClientPlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    fn mounted(&self) -> Result<(Context, ClientConfig, LinkRoutes), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), m.config.clone(), m.routes.clone()))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.link-client is not mounted"))
    }

    async fn connect(&self, ctx: Context, config: ClientConfig) -> Result<(), KernelError> {
        let host = ContextHost { ctx: ctx.clone() };
        let routes = api::fetch_routes(&host, &config)
            .await
            .map_err(kernel_error)?;
        api::register_tools(&host, &routes).await;
        *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedClient {
            ctx,
            config,
            routes,
        });
        Ok(())
    }
}

impl Default for DynaLinkClientPlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct ContextHost {
    ctx: Context,
}

impl Host for ContextHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            if response.body.is_empty() {
                return Ok(Value::Null);
            }
            response.parse_json().map_err(host_error)
        })
    }
}

impl PluginInstance for DynaLinkClientPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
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
                return self.connect(ctx, parsed).await;
            }
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
            if let Some(mounted) = prev {
                api::unregister_tools(&ContextHost { ctx: mounted.ctx }).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match (service, method) {
                (SERVICE, "configure") => {
                    let next: ClientConfig = input.parse_json()?;
                    if !next.is_configured() {
                        return Err(KernelError::plugin(
                            "invalid_config",
                            "bridge_url and token are required",
                        ));
                    }
                    let mounted = self.mounted()?;
                    self.connect(mounted.0, next).await?;
                    Payload::json(&serde_json::json!({ "configured": true }))
                }
                (SERVICE, "invoke_tool") => {
                    let (ctx, cfg, routes) = self.mounted()?;
                    let req: InvokeToolReq = input.parse_json()?;
                    api::invoke_tool(&ContextHost { ctx }, &cfg, &routes, req)
                        .await
                        .map_err(kernel_error)
                        .and_then(|res| Payload::json(&res))
                }
                (SERVICE, "call") => {
                    let (ctx, cfg, _) = self.mounted()?;
                    let req: LinkForwardReq = input.parse_json()?;
                    api::call(&ContextHost { ctx }, &cfg, req)
                        .await
                        .map_err(kernel_error)
                        .and_then(|res| Payload::json(&res))
                }
                (PROFILES_SERVICE, "complete") => {
                    let (ctx, cfg, _) = self.mounted()?;
                    let req: CompleteReq = input.parse_json()?;
                    api::complete(&ContextHost { ctx }, &cfg, req)
                        .await
                        .map_err(kernel_error)
                        .and_then(|res| Payload::json(&res))
                }
                _ => Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                )),
            }
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let (ctx, cfg, _) = match (topic, self.mounted()) {
                (topics::AGENT_PRE_MODEL | topics::AGENT_SYSTEM_PROMPT, Ok(mounted)) => mounted,
                (topics::AGENT_SYSTEM_PROMPT, Err(_)) => {
                    return Err(KernelError::plugin(
                        "not_configured",
                        "the link client has no bridge_url and token, so the box has no host prompt",
                    ));
                }
                _ => return Ok(InterceptOutcome::Pass(data)),
            };
            let host = ContextHost { ctx };
            let outcome = match topic {
                topics::AGENT_PRE_MODEL => {
                    let Ok(payload) = data.parse_json::<PreModelPayload>() else {
                        return Ok(InterceptOutcome::Pass(data));
                    };
                    let updated = api::on_pre_model(&host, &cfg, payload).await;
                    InterceptOutcome::Pass(Payload::json(&updated)?)
                }
                _ => {
                    let payload = data.parse_json::<SystemPromptPayload>()?;
                    let merged = match api::on_system_prompt(&host, &cfg, payload).await {
                        Ok(merged) => merged,
                        Err(err) => {
                            eprintln!(
                                "[{ID}][warn] the host's prompt did not arrive: {}: {}",
                                err.code, err.message
                            );
                            return Err(kernel_error(err));
                        }
                    };
                    InterceptOutcome::Pass(Payload::json(&merged)?)
                }
            };
            Ok(outcome)
        })
    }
}

fn host_error(error: KernelError) -> HostError {
    HostError::new("kernel", error.to_string())
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
