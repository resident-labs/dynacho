use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{ComputeState, ComputeStatus, ListRuntimesRes, PullChangesRes};
use sandbox_contracts::{METHOD_SANDBOX_ENSURE, SANDBOX_ROUTER_SERVICE, SandboxEnsureReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, encode, kv_delete, kv_get, kv_put};
use crate::manifest::{NS, RUNTIME_ID, RUNTIMES_SERVICE};

const SANDBOX_PREFIX: &str = "sandbox:";
const DEFAULT_SANDBOX_KEY: &str = "sandbox_default";

#[derive(Debug, Deserialize)]
pub(crate) struct SetSessionSandboxReq {
    pub session_id: String,
    #[serde(default)]
    pub runtime_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SetDefaultSandboxReq {
    #[serde(default)]
    pub runtime_id: String,
}

pub(crate) async fn set_session_sandbox<H: Host + ?Sized>(
    host: &H,
    req: SetSessionSandboxReq,
) -> Result<Value, HostError> {
    let sid = req.session_id.trim();
    if sid.is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    let key = format!("{SANDBOX_PREFIX}{sid}");
    let runtime_id = req.runtime_id.trim();
    if runtime_id.is_empty() {
        kv_delete(host, NS, &key).await?;
    } else {
        kv_put(host, NS, &key, &runtime_id.to_owned()).await?;
    }
    Ok(json!({ "ok": true }))
}

pub(crate) async fn set_default_sandbox<H: Host + ?Sized>(
    host: &H,
    req: SetDefaultSandboxReq,
) -> Result<Value, HostError> {
    let runtime_id = req.runtime_id.trim();
    if runtime_id.is_empty() {
        kv_delete(host, NS, DEFAULT_SANDBOX_KEY).await?;
    } else {
        kv_put(host, NS, DEFAULT_SANDBOX_KEY, &runtime_id.to_owned()).await?;
    }
    Ok(json!({ "ok": true }))
}

pub(crate) async fn resolve_sandbox_service<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Option<String> {
    let session_key = format!("{SANDBOX_PREFIX}{session_id}");
    if let Ok(Some(bound)) = kv_get::<H, String>(host, NS, &session_key).await {
        return resolve_runtime_id(host, &bound).await;
    }
    if let Ok(Some(default_id)) = kv_get::<H, String>(host, NS, DEFAULT_SANDBOX_KEY).await {
        return resolve_runtime_id(host, &default_id).await;
    }
    let listed = list_runtimes(host).await?;
    listed
        .runtimes
        .into_iter()
        .find(|rt| rt.service == SANDBOX_ROUTER_SERVICE)
        .map(|rt| rt.service)
}

pub(crate) async fn ensure_sandbox<H: Host + ?Sized>(
    host: &H,
    service: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let req = SandboxEnsureReq {
        session_id: session_id.to_owned(),
    };
    let _ = host.call(service, METHOD_SANDBOX_ENSURE, encode(&req)?).await?;
    Ok(())
}

pub(crate) async fn clear_sandbox<H: Host + ?Sized>(host: &H, service: &str, session_id: &str) {
    let _ = host
        .call(service, "clear", json!({ "session_id": session_id }))
        .await;
}

pub(crate) async fn forward_compute<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let session_id = input
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(service) = resolve_sandbox_service(host, &session_id).await {
        return host.call(&service, method, input).await;
    }
    default_local_compute(method, &session_id)
}

async fn resolve_runtime_id<H: Host + ?Sized>(host: &H, runtime_id: &str) -> Option<String> {
    let trimmed = runtime_id.trim();
    if trimmed.is_empty() || trimmed == "local" || trimmed == RUNTIME_ID {
        return None;
    }
    if trimmed.starts_with("service.") {
        return Some(trimmed.to_owned());
    }
    let listed = list_runtimes(host).await?;
    listed
        .runtimes
        .into_iter()
        .find(|rt| rt.id == trimmed)
        .map(|rt| rt.service)
}

async fn list_runtimes<H: Host + ?Sized>(host: &H) -> Option<ListRuntimesRes> {
    call_json(host, RUNTIMES_SERVICE, "list", &Value::Null)
        .await
        .ok()
}

fn default_local_compute(method: &str, session_id: &str) -> Result<Value, HostError> {
    match method {
        "compute_status" | "sleep_compute" => encode(&ComputeStatus {
            session_id: session_id.to_owned(),
            runtime_id: RUNTIME_ID.to_owned(),
            state: ComputeState::None,
            ..ComputeStatus::default()
        }),
        "pull_changes" => encode(&PullChangesRes::default()),
        "remote_git_status" => encode(&GitStatusRes::default()),
        "remote_git_diff" => encode(&GitDiffRes::default()),
        _ => Err(HostError::new("unknown_method", format!("unsupported {method}"))),
    }
}
