use std::sync::Mutex;

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Deserialize;
use serde_json::Value;

use crate::{Catalog, SERVICE};

#[cfg(test)]
mod tests;

const ID: &str = "dyna.marketplace";

#[derive(Default)]
pub struct DynaMarketplacePlugin {
    ctx: Mutex<Option<Context>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshReq {}

impl PluginInstance for DynaMarketplacePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![services::HTTP.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE)?;
            *self.ctx.lock().unwrap_or_else(|err| err.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.ctx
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
            if service != SERVICE || method != "refresh" {
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                ));
            }
            if !input.body.is_empty() {
                let RefreshReq {} = input.parse_json()?;
            }
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone()
                .ok_or_else(|| {
                    KernelError::plugin("not_mounted", "dyna.marketplace plugin is not mounted")
                })?;
            let index = nacho_plugin_repos::read_official_index(&ctx).await?;
            project_catalog(index)
        })
    }
}

fn project_catalog(index: Value) -> Result<Payload, KernelError> {
    let catalog: Catalog = serde_json::from_value(index)
        .map_err(|err| KernelError::plugin("invalid_catalog", err.to_string()))?;
    Payload::json(&catalog)
}
