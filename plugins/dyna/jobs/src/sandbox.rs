use nacho_contracts::runtime::{
    GetThreadSandboxReq, ListRuntimesRes, METHOD_SANDBOX_ENSURE, SandboxEnsureReq,
    SandboxEnsureRes, ThreadSandboxRes,
};
use nacho_contracts::services::RUNTIMES;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

pub(crate) async fn service(
    host: &dyn Host,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let session_id = session_id.to_owned();
    let binding: ThreadSandboxRes = call_json(
        host,
        RUNTIMES,
        "get_thread_sandbox",
        &GetThreadSandboxReq {
            session_id: session_id.clone(),
        },
    )
    .await?;
    if binding.runtime_id.is_none_or(|id| id == "local") {
        return Ok(None);
    }
    let sandbox: SandboxEnsureRes = call_json(
        host,
        RUNTIMES,
        METHOD_SANDBOX_ENSURE,
        &SandboxEnsureReq { session_id },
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
        .map(|runtime| Some(runtime.service))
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
