use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::api::{self, CallMeta, LinkState};
use crate::host::{Host, HostError, HostFuture};
use crate::http::{self, LinkServerHandle};
use crate::manifest::{DEFAULT_BIND_ADDR, ID, PROVIDES, REQUIRES, SERVICE, TOPIC_READY, VERSION};
use crate::models::{LinkConfig, PluginDeactivatedEvent};

struct MountedState {
    ctx: Context,
    state: Arc<LinkState>,
    server: LinkServerHandle,
}

pub struct DynaLinkNativePlugin {
    mounted: Mutex<Option<MountedState>>,
}

impl DynaLinkNativePlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    pub fn bind_addr(&self) -> Option<SocketAddr> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| m.server.addr)
    }

    fn mounted_pair(&self) -> Result<(Context, Arc<LinkState>), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), Arc::clone(&m.state)))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.link plugin is not mounted"))
    }
}

impl Default for DynaLinkNativePlugin {
    fn default() -> Self {
        Self::new()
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

impl PluginInstance for DynaLinkNativePlugin {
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
            let cfg: LinkConfig = if config.body.is_empty() {
                LinkConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let bind_addr = cfg
                .bind_addr
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_BIND_ADDR);
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(topics::PLUGIN_DEACTIVATED)?;
            let host = Arc::new(ContextHost { ctx: ctx.clone() });
            let server = http::spawn_server(bind_addr, host)
                .await
                .map_err(kernel_error)?;
            let url = format!("http://{}", server.addr);
            let state = Arc::new(LinkState::new(url.clone()));
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedState {
                ctx: ctx.clone(),
                state,
                server,
            });
            let _ = ctx.emit(TOPIC_READY, Payload::json(&json!({ "url": url }))?).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self
                .mounted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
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
            let (ctx, state) = self.mounted_pair()?;
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let meta = CallMeta {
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
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic != topics::PLUGIN_DEACTIVATED {
                return Ok(());
            }
            let Ok((ctx, state)) = self.mounted_pair() else {
                return Ok(());
            };
            let Ok(event) = data.parse_json::<PluginDeactivatedEvent>() else {
                return Ok(());
            };
            let host = ContextHost { ctx };
            let _ = api::on_plugin_deactivated(&state, &host, &event.plugin_id).await;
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
