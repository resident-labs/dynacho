use std::sync::Mutex;

use nacho_contracts::tools::{InvokeToolRes, PreInvokePayload};
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};

pub const OWNER_PLUGIN_ID: &str = "dyna.owner";
pub const OWNER_PLUGIN_VERSION: &str = "0.1.0";
const GITHUB_TOOL_PREFIX: &str = "github_";
const GATE_GUARD_PRIORITY: i32 = 100;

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
            let _ = ctx.intercept(topics::TOOLS_PRE_INVOKE, GATE_GUARD_PRIORITY)?;
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self.ctx.lock().unwrap_or_else(|err| err.into_inner()).take();
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != topics::TOOLS_PRE_INVOKE {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut payload: PreInvokePayload = data.parse_json()?;
            if !payload.tool_name.starts_with(GITHUB_TOOL_PREFIX) {
                return Ok(InterceptOutcome::Pass(data));
            }
            let ctx = self.context()?;
            if ops_gate_active(&ctx).await {
                return Ok(InterceptOutcome::Pass(data));
            }
            payload.result = Some(InvokeToolRes {
                ok: false,
                summary: "denied".to_owned(),
                output: json!({
                    "error": "github_gate_unavailable",
                    "state": "denied"
                })
                .to_string(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            });
            Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
        })
    }
}

async fn ops_gate_active(ctx: &Context) -> bool {
    let Ok(resp) = ctx
        .call_service(dyna_ops::SERVICE, "gate_active", Payload::empty())
        .await
    else {
        return false;
    };
    resp.parse_json::<Value>()
        .ok()
        .and_then(|v| v["active"].as_bool())
        == Some(true)
}
