use std::sync::Mutex;

use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api;
use crate::checkins;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_CHECKINS_TICK, TOPIC_REQUEST, VERSION,
};
use crate::models::{CheckinTickReq, CheckinsConfig};

struct MountedState {
    ctx: Context,
    cfg: CheckinsConfig,
}

pub struct DynaResponsibilitiesNativePlugin {
    mounted: Mutex<Option<MountedState>>,
    gate: Gate,
    tick_lock: tokio::sync::Mutex<()>,
}

impl DynaResponsibilitiesNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
            gate: Gate::default(),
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
                KernelError::plugin("not_mounted", "dyna.responsibilities is not mounted")
            })
    }
}

impl Default for DynaResponsibilitiesNativePlugin {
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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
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
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
        })
    }

    fn log(&self, level: &str, message: &str) {
        eprintln!("[{ID}][{level}] {message}");
    }
}

impl PluginInstance for DynaResponsibilitiesNativePlugin {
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
            let _ = ctx.intercept(TOPIC_REQUEST, 0)?;
            let _ = ctx.subscribe(TOPIC_CHECKINS_TICK)?;
            let host = ContextHost { ctx: ctx.clone() };
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedState {
                ctx,
                cfg: cfg.clone(),
            });
            checkins::schedule_tick(&cfg, &host).await;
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
                checkins::cancel_tick(&host).await;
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
            let (ctx, cfg) = self.mounted_pair()?;
            let value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            let host = ContextHost { ctx };
            let meta = api::CallMeta {
                service,
                method,
            };
            let _tick = if method == "checkin_tick" {
                Some(self.tick_lock.lock().await)
            } else {
                None
            };
            let out = api::dispatch(&host, &self.gate, &cfg, meta, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&out)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_CHECKINS_TICK {
                return Ok(());
            }
            let Ok((ctx, cfg)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost { ctx };
            {
                let _tick = self.tick_lock.lock().await;
                let _ = checkins::run_tick(&cfg, &host, CheckinTickReq::default()).await;
            }
            checkins::schedule_tick(&cfg, &host).await;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_REQUEST {
                return Ok(InterceptOutcome::Pass(data));
            }
            let (ctx, _) = self.mounted_pair()?;
            let value = if data.body.is_empty() {
                Value::Null
            } else {
                data.parse_json()?
            };
            let host = ContextHost { ctx };
            let out = api::on_request(&host, &self.gate, value)
                .await
                .map_err(kernel_error)?;
            Ok(InterceptOutcome::Halt(Payload::json(&out)?))
        })
    }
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
