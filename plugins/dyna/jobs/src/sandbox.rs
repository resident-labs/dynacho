use nacho_contracts::runtime::{
    GetThreadSandboxReq, ListRuntimesRes, METHOD_SANDBOX_ENSURE, SandboxEnsureReq,
    SandboxEnsureRes, ThreadSandboxRes,
};
use nacho_contracts::services::RUNTIMES;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

pub(crate) async fn is_bound(host: &dyn Host, session_id: &str) -> Result<bool, HostError> {
    let binding: ThreadSandboxRes = call_json(
        host,
        RUNTIMES,
        "get_thread_sandbox",
        &GetThreadSandboxReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    Ok(binding.runtime_id.is_some_and(|id| id != "local"))
}

pub(crate) async fn ensure(host: &dyn Host, session_id: &str) -> Result<String, HostError> {
    let sandbox: SandboxEnsureRes = call_json(
        host,
        RUNTIMES,
        METHOD_SANDBOX_ENSURE,
        &SandboxEnsureReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if !sandbox.ready {
        return Err(HostError::new(
            "sandbox_unavailable",
            "the sandbox is not ready",
        ));
    }
    let registered: ListRuntimesRes = call_json(host, RUNTIMES, "list", &Value::Null).await?;
    registered
        .runtimes
        .into_iter()
        .find(|runtime| runtime.id == sandbox.runtime_id)
        .map(|runtime| runtime.service)
        .ok_or_else(|| {
            HostError::new(
                "sandbox_unavailable",
                format!(
                    "the execution sandbox '{}' is not registered",
                    sandbox.runtime_id
                ),
            )
        })
}
