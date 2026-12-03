use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{
    ComputeState, ComputeStatus, GetThreadSandboxReq, ListRuntimesRes, PullChangesRes,
    ThreadSandboxRes,
};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{RUNTIME_ID, RUNTIMES_SERVICE};

pub(crate) async fn resolve_sandbox_service<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Option<String> {
    let bound = thread_sandbox_id(host, session_id).await?;
    resolve_runtime_id(host, &bound).await
}

async fn thread_sandbox_id<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    let req = GetThreadSandboxReq {
        session_id: session_id.to_owned(),
    };
    let res: ThreadSandboxRes = call_json(host, RUNTIMES_SERVICE, "get_thread_sandbox", &req)
        .await
        .ok()?;
    res.runtime_id.and_then(|id| {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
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
        match host.call(&service, method, input).await {
            Ok(val) => return Ok(val),
            Err(err) if matches!(err.code.as_str(), "unknown_method" | "service_not_found") => {}
            Err(err) => return Err(err),
        }
    }
    default_local_compute(method, &session_id)
}

async fn resolve_runtime_id<H: Host + ?Sized>(host: &H, runtime_id: &str) -> Option<String> {
    let trimmed = runtime_id.trim();
    if trimmed.is_empty() || trimmed == RUNTIME_ID || trimmed == "local" {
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
