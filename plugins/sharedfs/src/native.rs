use std::sync::Mutex;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    CONFIG_KEY, ID, NAMESPACE, PODMAN_SERVICE, PROVIDES, REQUIRES, SERVICE, VERSION,
};
use crate::store;
use crate::types::SharedFsConfig;

pub struct DynaSharedFsNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl DynaSharedFsNativePlugin {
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
                KernelError::plugin("not_mounted", "dyna.sharedfs plugin is not mounted")
            })
    }
}

impl Default for DynaSharedFsNativePlugin {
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
}

impl PluginInstance for DynaSharedFsNativePlugin {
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
            register_customizer(&host, "register_customizer").await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = prev {
                let host = ContextHost { ctx };
                register_customizer(&host, "unregister_customizer").await;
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
            let ctx = self.context()?;
            if service != SERVICE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            let host = ContextHost { ctx };
            invoke(&host, method, input).await
        })
    }
}

async fn register_customizer<H: Host>(host: &H, method: &str) {
    let payload = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "method": "customize_box",
    });
    if let Err(err) = host.call(PODMAN_SERVICE, method, payload).await
        && err.code != "service_not_found"
    {
        eprintln!(
            "warning: {ID} {method} on {PODMAN_SERVICE} failed: {}: {}",
            err.code, err.message
        );
    }
}

pub(crate) async fn invoke<H: Host>(
    host: &H,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    let value = request_json(&input)?;
    let output = api::dispatch(host, method, value)
        .await
        .map_err(kernel_error)?;
    Payload::json(&output)
}

pub(crate) async fn apply_mount_config<H: Host>(
    host: &H,
    config: &Payload,
) -> Result<(), KernelError> {
    if config.body.is_empty() {
        return Ok(());
    }
    let value: Value = config.parse_json()?;
    let Value::Object(map) = &value else {
        if value.is_null() {
            return Ok(());
        }
        return Err(KernelError::plugin(
            "invalid_config",
            "dyna.sharedfs mount config must be a JSON object or null",
        ));
    };
    if map.is_empty() {
        return Ok(());
    }
    let parsed: SharedFsConfig = serde_json::from_value(value).map_err(|err| {
        KernelError::plugin(
            "invalid_config",
            format!("invalid dyna.sharedfs config: {err}"),
        )
    })?;
    api::validate_config(&parsed).map_err(kernel_error)?;
    store::put(host, NAMESPACE, CONFIG_KEY, &parsed)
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
