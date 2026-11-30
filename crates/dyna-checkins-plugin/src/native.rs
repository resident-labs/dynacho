use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, TOPIC_TICK, VERSION};
use crate::models::{CheckinsConfig, TickReq};

struct MountedState {
    ctx: Context,
    cfg: CheckinsConfig,
}

pub struct DynaCheckinsNativePlugin {
    mounted: Mutex<Option<MountedState>>,
    tick_lock: tokio::sync::Mutex<()>,
}

impl DynaCheckinsNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
            tick_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn mounted_pair(&self) -> Result<(Context, CheckinsConfig), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), m.cfg.clone()))
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "dyna.checkins plugin is not mounted")
            })
    }
}

impl Default for DynaCheckinsNativePlugin {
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

impl PluginInstance for DynaCheckinsNativePlugin {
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
            let cfg: CheckinsConfig = if config.body.is_empty() {
                CheckinsConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(TOPIC_TICK)?;
            let host = ContextHost { ctx: ctx.clone() };
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedState {
                ctx,
                cfg: cfg.clone(),
            });
            api::schedule_tick(&cfg, &host).await;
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
                api::cancel_tick(&host).await;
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
            let (ctx, cfg) = self.mounted_pair()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = CallMeta {
                caller,
                service,
                method,
            };
            let _tick = if method == "tick" {
                Some(self.tick_lock.lock().await)
            } else {
                None
            };
            let output = api::dispatch(&cfg, &host, meta, value)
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
            if topic != TOPIC_TICK {
                return Ok(());
            }
            let Ok((ctx, cfg)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost { ctx };
            {
                let _tick = self.tick_lock.lock().await;
                let _ = api::run_tick(&cfg, &host, TickReq::default()).await;
            }
            api::schedule_tick(&cfg, &host).await;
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
