use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::integrations::cancel_owner_timers;
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_GITHUB_CREATED, TOPIC_GITHUB_POLL,
    TOPIC_ROOM_REPOS_UPDATED, TOPIC_SESSION_CLOSED, TOPIC_TICK, VERSION,
};

pub struct DynaSubscriptionsNativePlugin {
    ctx: Mutex<Option<Context>>,
    gate: Gate,
}

impl DynaSubscriptionsNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            gate: Gate::default(),
        }
    }

    fn mounted_ctx(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "dyna.subscriptions plugin is not mounted")
            })
    }
}

impl Default for DynaSubscriptionsNativePlugin {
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

impl PluginInstance for DynaSubscriptionsNativePlugin {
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
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(TOPIC_TICK)?;
            let _ = ctx.subscribe(TOPIC_GITHUB_POLL)?;
            let _ = ctx.subscribe(TOPIC_ROOM_REPOS_UPDATED)?;
            let _ = ctx.subscribe(TOPIC_GITHUB_CREATED)?;
            let host = ContextHost { ctx: ctx.clone() };
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            self.gate.clear_github_due_at();
            let _ = api::reconcile_storage(&host, &self.gate).await;
            crate::github_migrate::migrate_legacy_github_watches(&host, &self.gate)
                .await
                .map_err(kernel_error)?;
            let _ = api::reconcile_due(&host, &self.gate, host.now_ms()).await;
            crate::github_poll::rearm_github_timer(&host, &self.gate).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.gate.clear_github_due_at();
            let prev = self.ctx.lock().unwrap_or_else(|err| err.into_inner()).take();
            if let Some(ctx) = prev {
                let host = ContextHost { ctx };
                cancel_owner_timers(&host).await;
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
            let ctx = self.mounted_ctx()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = CallMeta {
                service,
                method,
            };
            let output = api::dispatch(&host, &self.gate, meta, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let Ok(ctx) = self.mounted_ctx() else {
                return Ok(());
            };
            let value = request_json(&data).unwrap_or(Value::Null);
            let host = ContextHost { ctx };
            api::on_event(&host, &self.gate, topic, value).await;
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
