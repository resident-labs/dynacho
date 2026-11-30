use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api::{self, CallMeta, RoomsState};
use crate::bridge::{self, BridgeHandle};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_AGENT_PRE_MODEL, TOPIC_ROOMS_TICK, VERSION,
};
use crate::models::{PreModelPayload, RoomsConfig};
use crate::tools;
use crate::wake;

struct MountedState {
    ctx: Context,
    state: Arc<RoomsState>,
    bridge: Option<BridgeHandle>,
}

pub struct DynaRoomsNativePlugin {
    mounted: Mutex<Option<MountedState>>,
}

impl DynaRoomsNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    pub fn bridge_addr(&self) -> Option<SocketAddr> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .and_then(|m| m.bridge.as_ref())
            .map(|b| b.addr)
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<RoomsState>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.state)))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.rooms plugin is not mounted"))
    }
}

impl Default for DynaRoomsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct ContextHost {
    ctx: Context,
    state: Arc<RoomsState>,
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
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

    fn spawn_wake(&self, room_id: String, session_id: String) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let host = self.clone();
        handle.spawn(async move {
            let _ = wake::wake_session(&host.state, &host, &room_id, &session_id).await;
        });
        true
    }

    fn spawn_steer(&self, room_id: String, session_id: String) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let host = self.clone();
        handle.spawn(async move {
            let _ = wake::steer_local_session(&host.state, &host, &room_id, &session_id).await;
        });
        true
    }
}

impl PluginInstance for DynaRoomsNativePlugin {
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
            let cfg: RoomsConfig = if config.body.is_empty() {
                RoomsConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.intercept(TOPIC_AGENT_PRE_MODEL, 0)?;
            let _ = ctx.subscribe(TOPIC_ROOMS_TICK)?;
            let state = Arc::new(RoomsState::new(cfg.clone()));
            let host = Arc::new(ContextHost {
                ctx: ctx.clone(),
                state: Arc::clone(&state),
            });
            let bridge_handle = match cfg.bridge_addr.as_deref() {
                Some(addr) if !addr.is_empty() => Some(
                    bridge::spawn_bridge(addr, Arc::clone(&state), Arc::clone(&host))
                        .await
                        .map_err(kernel_error)?,
                ),
                _ => None,
            };
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedState {
                ctx,
                state: Arc::clone(&state),
                bridge: bridge_handle,
            });
            tools::register_tools(&*host).await;
            let _ = wake::reconcile_startup(&state, &*host).await;
            wake::schedule_tick(&*host).await;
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
                let host = ContextHost {
                    ctx: mounted.ctx,
                    state: mounted.state,
                };
                tools::unregister_tools(&host).await;
                wake::cancel_tick(&host).await;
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
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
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
            if topic != TOPIC_ROOMS_TICK {
                return Ok(());
            }
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(());
            };
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
            wake::on_tick(&state, &host).await;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_AGENT_PRE_MODEL {
                return Ok(InterceptOutcome::Pass(data));
            }
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let Ok(payload) = data.parse_json::<PreModelPayload>() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let host = ContextHost {
                ctx,
                state: Arc::clone(&state),
            };
            match wake::on_pre_model_local(&state, &host, payload).await {
                Ok(updated) => Ok(InterceptOutcome::Pass(Payload::json(&updated)?)),
                Err(_) => Ok(InterceptOutcome::Pass(data)),
            }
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
    HostError::new("kernel", error.to_string())
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
