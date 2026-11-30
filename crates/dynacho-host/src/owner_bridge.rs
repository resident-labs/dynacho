use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};

pub const OWNER_PLUGIN_ID: &str = "dyna.owner";
pub const OWNER_PLUGIN_VERSION: &str = "0.1.0";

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
}
