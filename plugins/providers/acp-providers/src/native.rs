use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use dyna_session_contracts::{BoxedToolExclusionsQuery, TOPIC_BOXED_TOOL_EXCLUSIONS};
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use runtime_process::ProcessRuntime;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::api;
use crate::external_turn;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PRE_TURN_PRIORITY, PROVIDES, REQUIRES, SERVICE, TOPIC_UI_UPDATED,
    TOPIC_USAGE_REFRESH_REQUESTED, VERSION,
};
use crate::mcp;
use crate::supervisor::{DEFAULT_IDLE_TIMEOUT, DEFAULT_REAP_INTERVAL, spawn_reaper};
use crate::turn::AgentCliState;
use crate::vendor::AcpVendor;

#[derive(Debug, Default, Deserialize)]
struct PluginConfig {
    #[serde(default)]
    data_dir: Option<PathBuf>,
}

struct MountedState {
    ctx: Context,
    state: Arc<AgentCliState>,
    _reaper_shutdown: oneshot::Sender<()>,
}

pub struct DynaAgentCliNativePlugin {
    vendors: Vec<Arc<dyn AcpVendor>>,
    default_data_dir: PathBuf,
    process_runtime: Arc<dyn ProcessRuntime>,
    sandbox_mcp_binding: Result<SocketAddr, String>,
    require_rooms_admission: bool,
    mounted: Mutex<Option<MountedState>>,
}

impl DynaAgentCliNativePlugin {
    pub fn new(
        default_data_dir: PathBuf,
        vendors: Vec<Arc<dyn AcpVendor>>,
        process_runtime: Arc<dyn ProcessRuntime>,
        sandbox_mcp_binding: Result<SocketAddr, String>,
    ) -> Self {
        Self {
            vendors,
            default_data_dir,
            process_runtime,
            sandbox_mcp_binding,
            require_rooms_admission: false,
            mounted: Mutex::new(None),
        }
    }

    pub fn with_required_rooms_admission(mut self) -> Self {
        self.require_rooms_admission = true;
        self
    }

    pub fn sandbox_mcp_router(self: Arc<Self>) -> Router {
        mcp::sandbox_router(move || {
            let (ctx, state) = self.mounted_pair().ok()?;
            Some((
                Arc::new(ContextHost { ctx }),
                Arc::clone(&state.mcp_registry),
            ))
        })
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<AgentCliState>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.state)))
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "dyna.acp-agent plugin is not mounted")
            })
    }
}

#[derive(Clone)]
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }
}

impl PluginInstance for DynaAgentCliNativePlugin {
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
            let cfg: PluginConfig = if config.body.is_empty() {
                PluginConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let data_dir = cfg.data_dir.unwrap_or_else(|| self.default_data_dir.clone());
            let sandbox_mcp_addr = match &self.sandbox_mcp_binding {
                Ok(addr) => *addr,
                Err(err) => return Err(KernelError::plugin("mcp_bind", err.clone())),
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.intercept(topics::AGENT_PRE_TURN, PRE_TURN_PRIORITY)?;
            let _ = ctx.intercept(TOPIC_BOXED_TOOL_EXCLUSIONS, 0)?;
            let _ = ctx.subscribe(topics::AGENT_CANCEL_REQUESTED)?;
            let _ = ctx.subscribe(TOPIC_USAGE_REFRESH_REQUESTED)?;
            let host = Arc::new(ContextHost { ctx: ctx.clone() });
            let mut state = AgentCliState::new(
                data_dir,
                self.vendors.clone(),
                Arc::clone(&self.process_runtime),
            );
            state.require_rooms_admission = self.require_rooms_admission;
            state.mcp_addr = Some(sandbox_mcp_addr);
            let state = Arc::new(state);
            let emit_host = Arc::clone(&host);
            state.set_ui_notifier(Arc::new(move |reason| {
                let emit_host = Arc::clone(&emit_host);
                Box::pin(async move {
                    let _ = emit_host
                        .emit(TOPIC_UI_UPDATED, json!({ "reason": reason }))
                        .await;
                })
            }));
            api::register_services(&state, &*host)
                .await
                .map_err(kernel_error)?;
            let reaper_shutdown = spawn_reaper(
                Arc::clone(&state.supervisor),
                DEFAULT_REAP_INTERVAL,
                DEFAULT_IDLE_TIMEOUT,
            );
            *self.mounted.lock().unwrap_or_else(|e| e.into_inner()) = Some(MountedState {
                ctx,
                state,
                _reaper_shutdown: reaper_shutdown,
            });
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let state = self
                .mounted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|m| Arc::clone(&m.state));
            if let Some(state) = state {
                state.mcp_registry.begin_unmount();
                state.mcp_registry.wait_drained().await;
            }
            let taken = self
                .mounted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(mounted) = taken {
                let host = ContextHost { ctx: mounted.ctx };
                api::unregister_services(&mounted.state, &host).await;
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
            if service != SERVICE {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("dyna.acp-agent does not provide {service}"),
                ));
            }
            let (ctx, state) = self.mounted_pair()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let output = api::dispatch(&state, &host, method, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let Ok((_, state)) = self.mounted_pair() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            if topic == TOPIC_BOXED_TOOL_EXCLUSIONS {
                let query: BoxedToolExclusionsQuery = data.parse_json()?;
                let reply = state.mcp_registry.boxed_tool_exclusions(&query.session_id);
                return Ok(InterceptOutcome::Halt(Payload::json(&reply)?));
            }
            if topic != topics::AGENT_PRE_TURN {
                return Ok(InterceptOutcome::Pass(data));
            }
            let value = request_json(&data)?;
            match external_turn::on_pre_turn(&state, value) {
                Ok(updated) => Ok(InterceptOutcome::Pass(Payload::json(&updated)?)),
                Err(_) => Ok(InterceptOutcome::Pass(data)),
            }
        })
    }

    fn on_event<'a>(&'a self, topic: &'a str, data: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(());
            };
            let payload = request_json(&data).unwrap_or(Value::Null);
            let host = ContextHost { ctx };
            if topic == topics::AGENT_CANCEL_REQUESTED {
                if let Ok(req) = serde_json::from_value(payload) {
                    let _ = external_turn::cancel_external_turn(&state, &host, req).await;
                }
                return Ok(());
            }
            if topic != TOPIC_USAGE_REFRESH_REQUESTED {
                return Ok(());
            }
            let source_id = payload
                .get("source_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            crate::usage_sync::handle_refresh_requested(&state, &host, source_id.as_deref()).await;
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
