mod contracts;

use std::future::Future;

pub use contracts::{
    GetThreadSandboxReq, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE,
    METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq,
    SandboxEnsureRes, SandboxInvokeToolReq, SandboxInvokeToolRes, SandboxListToolsReq,
    SandboxListToolsRes, SetThreadSandboxReq, ThreadSandboxRes,
};
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::services::RUNTIMES;
use serde_json::{Value, json};

const LOCAL_BINDING: &str = "local";

#[derive(Debug)]
pub enum LookupError<E> {
    Call(E),
    Decode(serde_json::Error),
}

pub async fn bound_runtime_id<E, F>(
    call: impl FnOnce(&'static str, &'static str, Value) -> F,
    session_id: &str,
) -> Result<Option<String>, LookupError<E>>
where
    F: Future<Output = Result<Value, E>>,
{
    let value = call(
        RUNTIMES,
        "get_thread_sandbox",
        json!({ "session_id": session_id }),
    )
    .await
    .map_err(LookupError::Call)?;
    let binding: ThreadSandboxRes = serde_json::from_value(value).map_err(LookupError::Decode)?;
    Ok(binding
        .runtime_id
        .filter(|id| !id.is_empty() && id != LOCAL_BINDING))
}

pub async fn registered_runtime_service<E, F>(
    call: impl FnOnce(&'static str, &'static str, Value) -> F,
    runtime_id: &str,
) -> Result<Option<String>, LookupError<E>>
where
    F: Future<Output = Result<Value, E>>,
{
    let value = call(RUNTIMES, "list", Value::Null)
        .await
        .map_err(LookupError::Call)?;
    let listed: ListRuntimesRes = serde_json::from_value(value).map_err(LookupError::Decode)?;
    Ok(listed
        .runtimes
        .into_iter()
        .find(|rt| rt.id == runtime_id)
        .map(|rt| rt.service))
}

pub async fn bound_service<E, F>(
    mut call: impl FnMut(&'static str, &'static str, Value) -> F,
    session_id: &str,
) -> Result<Option<String>, LookupError<E>>
where
    F: Future<Output = Result<Value, E>>,
{
    let Some(runtime_id) = bound_runtime_id(&mut call, session_id).await? else {
        return Ok(None);
    };
    registered_runtime_service(call, &runtime_id).await
}

#[cfg(test)]
mod tests;
