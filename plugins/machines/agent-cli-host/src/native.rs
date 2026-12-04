use std::sync::Arc;

use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use runtime_process::{
    METHOD_PROCESS_CLOSE, METHOD_PROCESS_READ, METHOD_PROCESS_SPAWN, METHOD_PROCESS_WRITE,
};
use serde::de::DeserializeOwned;

use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
use crate::process::{ProcessError, ProcessManager};

#[derive(Default)]
pub struct AgentCliHostNativePlugin {
    manager: Arc<ProcessManager>,
}

impl AgentCliHostNativePlugin {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PluginInstance for AgentCliHostNativePlugin {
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
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        let manager = Arc::clone(&self.manager);
        Box::pin(async move {
            manager.close_all().await;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let manager = Arc::clone(&self.manager);
        Box::pin(async move {
            if service != SERVICE {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("{ID} does not provide {service}"),
                ));
            }
            dispatch(&manager, method, input).await
        })
    }
}

async fn dispatch(
    manager: &ProcessManager,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        METHOD_PROCESS_SPAWN => {
            let res = manager.spawn(parse_req(&input)?).map_err(kernel_err)?;
            Payload::json(&res)
        }
        METHOD_PROCESS_WRITE => {
            manager
                .write(parse_req(&input)?)
                .await
                .map_err(kernel_err)?;
            Ok(Payload::empty())
        }
        METHOD_PROCESS_READ => {
            let res = manager.read(parse_req(&input)?).await.map_err(kernel_err)?;
            Payload::json(&res)
        }
        METHOD_PROCESS_CLOSE => {
            manager
                .close(parse_req(&input)?)
                .await
                .map_err(kernel_err)?;
            Ok(Payload::empty())
        }
        _ => Err(KernelError::plugin(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

fn parse_req<T: DeserializeOwned>(input: &Payload) -> Result<T, KernelError> {
    input.parse_json()
}

fn kernel_err(err: ProcessError) -> KernelError {
    KernelError::plugin(err.code, err.message)
}
