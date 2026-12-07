use std::collections::HashMap;
use std::sync::Mutex;

use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

use crate::api;
use crate::host::decode;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    ID, PRE_TURN_RESOLVE_PRIORITY, PRE_TURN_RESTORE_PRIORITY, PROVIDES, REQUIRES, SERVICE,
    SYSTEM_PROMPT_PRIORITY, TOPIC_OPS_CLASSIFY, TOPIC_PROFILES_LOOKUP, VERSION,
};
use crate::prompt;
use crate::route;
use crate::settings::{self, Ui};
use crate::tools;

pub struct DynaProfilesNativePlugin {
    ctx: Mutex<Option<Context>>,
    ui: Ui,
    pre_turn_profiles: Mutex<HashMap<(String, u64), String>>,
}

impl DynaProfilesNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            ui: Ui::default(),
            pre_turn_profiles: Mutex::new(HashMap::new()),
        }
    }

    fn host(&self) -> Result<ContextHost, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .map(|ctx| ContextHost { ctx })
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.profiles is not mounted"))
    }
}

impl Default for DynaProfilesNativePlugin {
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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }
}

impl PluginInstance for DynaProfilesNativePlugin {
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
            let _ = ctx.intercept(TOPIC_PROFILES_LOOKUP, 0)?;
            let _ = ctx.intercept(TOPIC_OPS_CLASSIFY, 0)?;
            let _ = ctx.intercept(topics::AGENT_SYSTEM_PROMPT, SYSTEM_PROMPT_PRIORITY)?;
            let _ = ctx.intercept(topics::AGENT_PRE_TURN, PRE_TURN_RESOLVE_PRIORITY)?;
            let _ = ctx.intercept(topics::AGENT_PRE_TURN, PRE_TURN_RESTORE_PRIORITY)?;
            let host = ContextHost { ctx: ctx.clone() };
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            tools::register_tools(&host).await;
            settings::register(&host).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .ctx
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
            if let Some(ctx) = prev {
                let host = ContextHost { ctx };
                tools::unregister_tools(&host).await;
                settings::unregister(&host).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let host = self.host()?;
            let value = request_json(&input)?;
            match method {
                "render_ui" => {
                    let req: RenderReq = decode(value).map_err(kernel_error)?;
                    if req.slot != settings::SLOT {
                        return Err(kernel_error(settings::unknown_slot(&req.slot)));
                    }
                    Payload::json(&settings::render(&host, &self.ui).await)
                }
                "ui_action" => {
                    let req: UiActionReq = decode(value).map_err(kernel_error)?;
                    let res = settings::handle_action(&host, &self.ui, req).await;
                    let updated =
                        Payload::json(&serde_json::json!({ "kind": "profiles", "plugin_id": ID }))?;
                    let _ = host.ctx.emit(topics::UI_UPDATED, updated).await;
                    Payload::json(&res)
                }
                _ => {
                    let output = api::dispatch(&host, method, value)
                        .await
                        .map_err(kernel_error)?;
                    Payload::json(&output)
                }
            }
        })
    }

    fn on_event<'a>(
        &'a self,
        _topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move { Ok(()) })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_PROFILES_LOOKUP {
                let host = self.host()?;
                let value = request_json(&data)?;
                let out = api::on_lookup(&host, value).await.map_err(kernel_error)?;
                return Ok(InterceptOutcome::Halt(Payload::json(&out)?));
            }
            if topic == TOPIC_OPS_CLASSIFY {
                let Ok(host) = self.host() else {
                    return Ok(InterceptOutcome::Pass(data));
                };
                return crate::ops_policy::classify(&host, data).await;
            }
            let Ok(host) = self.host() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let value = request_json(&data)?;
            let updated = match topic {
                topics::AGENT_SYSTEM_PROMPT => prompt::on_system_prompt(&host, value).await,
                topics::AGENT_PRE_TURN => {
                    route::on_pre_turn(&host, &self.pre_turn_profiles, value).await
                }
                _ => return Ok(InterceptOutcome::Pass(data)),
            };
            match updated {
                Ok(next) => Ok(InterceptOutcome::Pass(Payload::json(&next)?)),
                Err(_) => Ok(InterceptOutcome::Pass(data)),
            }
        })
    }
}

#[derive(serde::Deserialize)]
struct RenderReq {
    slot: String,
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
