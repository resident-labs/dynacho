use std::sync::Mutex;

use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api::{self, ClientConfig};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROFILES_SERVICE, PROVIDES, REQUIRES, SERVICE, VERSION};

struct MountedClient {
    ctx: Context,
    config: ClientConfig,
}

pub struct DynaRoomsClientPlugin {
    mounted: Mutex<Option<MountedClient>>,
}

impl DynaRoomsClientPlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    fn mounted_pair(&self) -> Result<(Context, ClientConfig), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), m.config.clone()))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.rooms-client is not mounted"))
    }
}

impl Default for DynaRoomsClientPlugin {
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

impl PluginInstance for DynaRoomsClientPlugin {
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
            let _ = ctx.intercept(topics::AGENT_PRE_MODEL, 0)?;
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedClient {
                ctx: ctx.clone(),
                config: parsed,
            });
            let host = ContextHost { ctx };
            api::register_tools(&host).await;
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
                let host = ContextHost { ctx: mounted.ctx };
                api::unregister_tools(&host).await;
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
                    let mut guard = self.mounted.lock().unwrap_or_else(|err| err.into_inner());
                    let mounted = guard.as_mut().ok_or_else(|| {
                        KernelError::plugin("not_mounted", "dyna.rooms-client is not mounted")
                    })?;
                    mounted.config = next;
                    Payload::json(&serde_json::json!({ "configured": true }))
                }
                (SERVICE, "invoke_tool") => {
                    let (ctx, cfg) = self.mounted_pair()?;
                    let req: InvokeToolReq = input.parse_json()?;
                    let host = ContextHost { ctx };
                    let res = api::invoke_tool(&host, &cfg, req)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&res)
                }
                (PROFILES_SERVICE, "complete") => {
                    let (ctx, cfg) = self.mounted_pair()?;
                    let req: CompleteReq = input.parse_json()?;
                    let host = ContextHost { ctx };
                    let res = api::complete(&host, &cfg, req)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&res)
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
            if topic != topics::AGENT_PRE_MODEL {
                return Ok(InterceptOutcome::Pass(data));
            }
            let Ok((ctx, cfg)) = self.mounted_pair() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let Ok(payload) = data.parse_json::<PreModelPayload>() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let host = ContextHost { ctx };
            let updated = api::on_pre_model(&host, &cfg, payload).await;
            Ok(InterceptOutcome::Pass(Payload::json(&updated)?))
        })
    }
}

fn host_error(error: KernelError) -> HostError {
    HostError::new("kernel", error.to_string())
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
