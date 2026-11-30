use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api::{self, CallMeta, CiPluginConfig, CiState};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_CI_TICK, VERSION};

struct MountedState {
    ctx: Context,
    state: Arc<CiState>,
}

pub struct DynaCiNativePlugin {
    mounted: Mutex<Option<MountedState>>,
}

impl DynaCiNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<CiState>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.state)))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.ci plugin is not mounted"))
    }
}

impl Default for DynaCiNativePlugin {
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
            response_json(&response)
        })
    }
}

impl PluginInstance for DynaCiNativePlugin {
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
            let cfg: CiPluginConfig = if config.body.is_empty() {
                CiPluginConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(TOPIC_CI_TICK)?;
            let _ = ctx.subscribe(topics::GITHUB_UPDATED)?;
            let host = Arc::new(ContextHost { ctx: ctx.clone() });
            let state = Arc::new(CiState::new(Arc::clone(&host) as Arc<dyn Host>, &cfg));
            *self.mounted.lock().unwrap_or_else(|e| e.into_inner()) = Some(MountedState {
                ctx,
                state: Arc::clone(&state),
            });
            api::refresh_credentials(&state, host.as_ref()).await;
            api::schedule_tick(host.as_ref()).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(mounted) = prev {
                let host = ContextHost { ctx: mounted.ctx };
                api::cancel_timers(&host).await;
                mounted.state.pool.shutdown().await;
            }
            Ok(())
        })
    }

    fn invoke_service_from<'a>(
        &'a self,
        caller: Option<&'a str>,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let (ctx, state) = self.mounted_pair()?;
            if service == SERVICE {
                api::caller_policy().check_kernel(caller, method)?;
            }
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = CallMeta {
                caller,
                service,
                method,
            };
            let output = api::dispatch(&state, &host, meta, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost { ctx };
            if topic == topics::GITHUB_UPDATED {
                api::refresh_credentials(&state, &host).await;
            } else if topic == TOPIC_CI_TICK {
                let _ = state.pool.tick().await;
                api::schedule_tick(&host).await;
            }
            Ok(())
        })
    }
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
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

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::ServiceNotFound(svc) => {
            HostError::new("service_not_found", format!("service '{svc}' not found"))
        }
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
