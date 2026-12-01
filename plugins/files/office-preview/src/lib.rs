#![forbid(unsafe_code)]

pub mod manifest;

#[cfg(test)]
mod tests;

use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::manifest::{
    ID, MEDIA_VIEWER_SERVICE, OFFICE_EXTENSIONS, OFFICE_MIME_TYPES, PREVIEW_URL, VERSION,
};

#[derive(Default)]
pub struct DynaOfficePreviewNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl DynaOfficePreviewNativePlugin {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PluginInstance for DynaOfficePreviewNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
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
            let payload = Payload::json(&json!({
                "plugin_id": ID,
                "extensions": OFFICE_EXTENSIONS,
                "mime_types": OFFICE_MIME_TYPES,
                "preview_url": PREVIEW_URL,
            }))?;
            match ctx
                .call_service(MEDIA_VIEWER_SERVICE, "register_previewer", payload)
                .await
            {
                Ok(_) | Err(KernelError::ServiceNotFound(_)) => {}
                Err(err) => return Err(err),
            }
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount(&self) -> BoxFuture<'_, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(ctx) = ctx {
                let payload = Payload::json(&json!({ "plugin_id": ID }))?;
                match ctx
                    .call_service(MEDIA_VIEWER_SERVICE, "unregister_plugin", payload)
                    .await
                {
                    Ok(_) | Err(KernelError::ServiceNotFound(_)) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })
    }
}
