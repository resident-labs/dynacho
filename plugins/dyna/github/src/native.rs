use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde::Deserialize;
use serde_json::Value;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::integrations::{cancel_timers, schedule_tick};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, SYSTEM_PROMPT_PRIORITY, TICK_INTERVAL_MS, TOPIC_ROOM_DELETED,
    TOPIC_SESSION_CLOSED, TOPIC_SYSTEM_PROMPT, TOPIC_TICK, TOPIC_TRANSFERRED,
    TOPIC_WORKSPACE_PREPARE, VERSION, WORKSPACE_PREPARE_PRIORITY,
};
use crate::ops::PluginState;
use crate::repo_registry::reconcile_room_watches;
use crate::tools;

#[derive(Debug, Default, Deserialize)]
struct MountConfig {
    #[serde(default)]
    git_base_url: Option<String>,
}

pub struct DynaGithubNativePlugin {
    ctx: Mutex<Option<Context>>,
    state: PluginState,
    gate: Arc<Gate>,
}

impl DynaGithubNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            state: PluginState::new(),
            gate: Arc::new(Gate::default()),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.github plugin is not mounted"))
    }
}

impl Default for DynaGithubNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct ContextHost {
    ctx: Context,
    gate: Arc<Gate>,
}

impl Host for ContextHost {
    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn log(&self, level: &str, message: &str) {
        eprintln!("[{ID}][{level}] {message}");
    }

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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            ctx.emit(topic, payload)
                .await
                .map(|_| ())
                .map_err(host_error)
        })
    }
}

impl PluginInstance for DynaGithubNativePlugin {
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
            if !config.body.is_empty()
                && let Ok(cfg) = config.parse_json::<MountConfig>()
            {
                self.state.set_git_base_url(cfg.git_base_url);
            }
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(topics::GITHUB_UPDATED)?;
            let _ = ctx.subscribe(TOPIC_TRANSFERRED)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(TOPIC_ROOM_DELETED)?;
            let _ = ctx.subscribe(TOPIC_TICK)?;
            let _ = ctx.intercept(TOPIC_WORKSPACE_PREPARE, WORKSPACE_PREPARE_PRIORITY)?;
            let _ = ctx.intercept(TOPIC_SYSTEM_PROMPT, SYSTEM_PROMPT_PRIORITY)?;
            let host = ContextHost {
                ctx: ctx.clone(),
                gate: Arc::clone(&self.gate),
            };
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            tools::register_tools(&host).await;
            schedule_tick(&host, TICK_INTERVAL_MS).await;
            reconcile_room_watches(&host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = prev {
                let host = ContextHost {
                    ctx,
                    gate: Arc::clone(&self.gate),
                };
                tools::unregister_tools(&host).await;
                cancel_timers(&host).await;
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
            let ctx = self.context()?;
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx,
                gate: Arc::clone(&self.gate),
            });
            let value = request_json(&input)?;
            let output = api::dispatch(&self.state, host, (service, method), value)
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
            let Ok(ctx) = self.context() else {
                return Ok(());
            };
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx,
                gate: Arc::clone(&self.gate),
            });
            let value = request_json(&data).unwrap_or(Value::Null);
            let _ = api::on_event(&self.state, host, topic, value).await;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_WORKSPACE_PREPARE && topic != TOPIC_SYSTEM_PROMPT {
                return Ok(InterceptOutcome::Pass(data));
            }
            let ctx = self.context()?;
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx,
                gate: Arc::clone(&self.gate),
            });
            let value = request_json(&data)?;
            let output = api::on_intercept(&self.state, host, topic, value)
                .await
                .map_err(kernel_error)?;
            Ok(InterceptOutcome::Pass(Payload::json(&output)?))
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
