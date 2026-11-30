use std::sync::{Arc, Mutex};

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api::{self, CallMeta};
use crate::engine::{RespTransferredEvent, SessionClosedEvent, SessionStepEvent, WorkflowEngine};
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::integrations;
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_LINK_READY, TOPIC_RESP_TRANSFERRED,
    TOPIC_SESSION_CLOSED, TOPIC_SESSION_STEP, TOPIC_SESSION_TURN_SETTLED, TOPIC_TICK, VERSION,
};
use crate::workers::TurnSettledEvent;

struct MountedState {
    ctx: Context,
    engine: Arc<WorkflowEngine>,
}

pub struct DynaWorkflowsNativePlugin {
    mounted: Mutex<Option<MountedState>>,
    gate: Arc<Gate>,
}

impl DynaWorkflowsNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
            gate: Arc::new(Gate::default()),
        }
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<WorkflowEngine>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.engine)))
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "dyna.workflows plugin is not mounted")
            })
    }
}

impl Default for DynaWorkflowsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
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
}

impl PluginInstance for DynaWorkflowsNativePlugin {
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
            let _ = ctx.subscribe(TOPIC_SESSION_STEP)?;
            let _ = ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
            let _ = ctx.subscribe(TOPIC_SESSION_CLOSED)?;
            let _ = ctx.subscribe(TOPIC_RESP_TRANSFERRED)?;
            let _ = ctx.subscribe(TOPIC_LINK_READY)?;
            let _ = ctx.subscribe(TOPIC_TICK)?;
            let engine = Arc::new(WorkflowEngine::new());
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx: ctx.clone(),
                gate: Arc::clone(&self.gate),
            });
            *self.mounted.lock().unwrap_or_else(|e| e.into_inner()) = Some(MountedState {
                ctx,
                engine: Arc::clone(&engine),
            });
            integrations::register_link_allowlist(&*host).await;
            engine.mount_recovery(host).await;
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
                mounted.engine.cancel_all();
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
            let (ctx, engine) = self.mounted_pair()?;
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx,
                gate: Arc::clone(&self.gate),
            });
            let value = request_json(&input)?;
            let meta = CallMeta {
                caller,
                service,
                method,
            };
            let output = api::dispatch(&engine, host, meta, value)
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
            let Ok((ctx, engine)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost {
                ctx,
                gate: Arc::clone(&self.gate),
            };
            match topic {
                TOPIC_LINK_READY => integrations::register_link_allowlist(&host).await,
                TOPIC_SESSION_STEP => {
                    if let Ok(ev) = data.parse_json::<SessionStepEvent>() {
                        engine.on_session_step(&host, ev).await;
                    }
                }
                TOPIC_SESSION_TURN_SETTLED => {
                    if let Ok(ev) = data.parse_json::<TurnSettledEvent>() {
                        engine.on_session_turn_settled(&host, ev).await;
                    }
                }
                TOPIC_SESSION_CLOSED => {
                    if let Ok(ev) = data.parse_json::<SessionClosedEvent>() {
                        engine.on_session_closed(&host, ev).await;
                    }
                }
                TOPIC_RESP_TRANSFERRED => {
                    if let Ok(ev) = data.parse_json::<RespTransferredEvent>() {
                        engine.on_responsibilities_transferred(&host, ev).await;
                    }
                }
                _ => {}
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
