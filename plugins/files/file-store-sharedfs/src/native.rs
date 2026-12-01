use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{CONFIG_KEY, CONFIG_NS, ID, PROVIDES, REQUIRES, SERVICE, VERSION};
use crate::store;
use crate::types::FileStoreSharedFsConfig;

pub struct DynaFileStoreSharedFsNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl DynaFileStoreSharedFsNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "dyna.file-store-sharedfs plugin is not mounted")
            })
    }
}

impl Default for DynaFileStoreSharedFsNativePlugin {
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }
}

impl PluginInstance for DynaFileStoreSharedFsNativePlugin {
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
            let _ = ctx.provide_service(SERVICE)?;
            let host = ContextHost { ctx: ctx.clone() };
            apply_mount_config(&host, &config).await?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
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
            let ctx = self.context()?;
            if service != SERVICE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            let output = api::dispatch(&host, method, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }
}

async fn apply_mount_config<H: Host>(host: &H, config: &Payload) -> Result<(), KernelError> {
    if config.body.is_empty() {
        return Ok(());
    }
    let value: Value = config.parse_json()?;
    if value.is_null() {
        return Ok(());
    }
    let Value::Object(map) = &value else {
        return Err(KernelError::plugin(
            "invalid_config",
            "dyna.file-store-sharedfs mount config must be a JSON object or null",
        ));
    };
    if map.is_empty() {
        return Ok(());
    }
    let parsed: FileStoreSharedFsConfig = serde_json::from_value(value).map_err(|err| {
        KernelError::plugin(
            "invalid_config",
            format!("invalid dyna.file-store-sharedfs config: {err}"),
        )
    })?;
    store::put(host, CONFIG_NS, CONFIG_KEY, &parsed)
        .await
        .map_err(kernel_error)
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
