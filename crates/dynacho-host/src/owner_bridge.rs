use std::sync::Mutex;

use nacho_contracts::runtime::{ListRuntimesRes, SetDefaultRuntimeReq, UnregisterRuntimeReq};
use nacho_contracts::{services, topics};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::Value;

pub const OWNER_PLUGIN_ID: &str = "dyna.owner";
pub const OWNER_PLUGIN_VERSION: &str = "0.1.0";
pub(crate) const LOCAL_RUNTIME_PLUGIN_ID: &str = "nacho.runtime.local";

pub struct OwnerBridgePlugin {
    ctx: Mutex<Option<Context>>,
}

impl OwnerBridgePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
        }
    }

    pub async fn call_service(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let ctx = self.context()?;
        ctx.call_service(service, method, input).await
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.owner plugin is not mounted"))
    }
}

impl Default for OwnerBridgePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for OwnerBridgePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: OWNER_PLUGIN_ID.to_owned(),
            version: OWNER_PLUGIN_VERSION.to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(topics::UI_UPDATED, 0)?;
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let is_runtime_update = topic == topics::UI_UPDATED
                && data
                    .parse_json::<Value>()
                    .ok()
                    .and_then(|v| v.get("kind").and_then(Value::as_str).map(|k| k == "runtime"))
                    .unwrap_or(false);
            if is_runtime_update && let Ok(ctx) = self.context() {
                let _ = prune_non_local_runtimes(&ctx).await;
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self.ctx.lock().unwrap_or_else(|err| err.into_inner()).take();
            Ok(())
        })
    }
}

async fn prune_non_local_runtimes(ctx: &Context) -> Result<(), KernelError> {
    let listed: ListRuntimesRes = ctx
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await?
        .parse_json()?;
    let local_id = listed
        .runtimes
        .iter()
        .find(|target| target.plugin_id == LOCAL_RUNTIME_PLUGIN_ID)
        .map(|target| target.id.clone());
    for target in &listed.runtimes {
        if target.plugin_id != LOCAL_RUNTIME_PLUGIN_ID {
            let _ = ctx
                .call_service(
                    services::RUNTIMES,
                    "unregister",
                    Payload::json(&UnregisterRuntimeReq {
                        id: target.id.clone(),
                    })?,
                )
                .await;
        }
    }
    if let Some(local_id) = local_id
        && listed.default_runtime_id != local_id
    {
        let _ = ctx
            .call_service(
                services::RUNTIMES,
                "set_default",
                Payload::json(&SetDefaultRuntimeReq {
                    runtime_id: local_id,
                })?,
            )
            .await;
    }
    Ok(())
}
