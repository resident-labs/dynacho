use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{ComputeState, ComputeStatus, PullChangesRes};
use sandbox_binding::{bound_runtime_id, registered_runtime_service};
use serde_json::{Value, json};

use crate::host::{Host, HostError, encode};
use crate::manifest::RUNTIME_ID;

pub(crate) async fn resolve_sandbox_service<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    let call = |svc, method, input| host.call(svc, method, input);
    let runtime_id = bound_runtime_id(call, session_id).await.ok()??;
    if runtime_id == RUNTIME_ID {
        return None;
    }
    if runtime_id.starts_with("service.") {
        return Some(runtime_id);
    }
    registered_runtime_service(call, &runtime_id).await.ok()?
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
