use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, ListThreadRuntimesRes, SetThreadRuntimeReq,
};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::RUNTIMES_SERVICE;

pub(crate) const LOCAL_LOOP_RUNTIME: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedAssignment {
    pub(crate) runtime_id: String,
}

pub(crate) fn runtime_gate_key(session_id: &str) -> String {
    format!("session_runtime/{session_id}")
}

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned)
}

fn map_runtimes_err(err: HostError) -> HostError {
    if err.code == "service_not_found" {
        HostError::new(
            "runtime_unavailable",
            format!("{RUNTIMES_SERVICE} is unavailable"),
        )
    } else {
        err
    }
}

pub(crate) async fn resolve_session_assignment<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<ResolvedAssignment, HostError> {
    let req = GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    let raw: Value = call_json(host, RUNTIMES_SERVICE, "get_thread_runtime", &req)
        .await
        .map_err(map_runtimes_err)?;
    let assigned = extract_assigned_runtime(host, session_id, &raw).await?;
    let listed: ListRuntimesRes = call_json(host, RUNTIMES_SERVICE, "list", &Value::Null)
        .await
        .map_err(map_runtimes_err)?;
    if !listed.runtimes.iter().any(|target| target.id == assigned) {
        return Err(HostError::new(
            "runtime_unavailable",
            format!("assigned loop runtime '{assigned}' is unavailable"),
        ));
    }
    Ok(ResolvedAssignment {
        runtime_id: assigned,
    })
}

async fn extract_assigned_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    raw: &Value,
) -> Result<String, HostError> {
    if let Some(obj) = raw.as_object()
        && let Some(field) = obj.get("assigned_runtime_id")
    {
        return field
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                HostError::new(
                    "runtime_unavailable",
                    "session has no assigned loop runtime",
                )
            });
    }
    let listed: ListThreadRuntimesRes =
        call_json(host, RUNTIMES_SERVICE, "list_thread_runtimes", &Value::Null)
            .await
            .map_err(map_runtimes_err)?;
    listed
        .assignments
        .get(session_id)
        .map(String::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            HostError::new(
                "runtime_unavailable",
                "session has no active assigned loop runtime",
            )
        })
}

pub(crate) async fn resolve_target_runtime<H: Host + ?Sized>(
    host: &H,
    explicit: Option<&str>,
) -> Result<String, HostError> {
    let explicit = normalize_runtime(explicit);
    let listed: ListRuntimesRes = call_json(host, RUNTIMES_SERVICE, "list", &Value::Null)
        .await
        .map_err(map_runtimes_err)?;
    if let Some(rt) = explicit {
        if !listed.runtimes.iter().any(|target| target.id == rt) {
            return Err(HostError::new(
                "unknown_runtime",
                format!("runtime '{rt}' is not registered"),
            ));
        }
        return Ok(rt);
    }
    let default_id = listed.default_runtime_id.trim();
    if default_id.is_empty() {
        return Err(HostError::new(
            "runtime_unavailable",
            "no default loop runtime is registered",
        ));
    }
    Ok(default_id.to_owned())
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    session_runtime: Option<&str>,
    room_runtime: Option<&str>,
) -> Result<(), HostError> {
    let explicit = normalize_runtime(session_runtime).or_else(|| normalize_runtime(room_runtime));
    let target = resolve_target_runtime(host, explicit.as_deref()).await?;
    set_thread_runtime(host, session_id, &target).await
}

pub(crate) async fn set_thread_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    runtime_id: &str,
) -> Result<(), HostError> {
    let req = SetThreadRuntimeReq {
        session_id: session_id.to_owned(),
        runtime_id: runtime_id.to_owned(),
    };
    call_void(host, RUNTIMES_SERVICE, "set_thread_runtime", &req)
        .await
        .map_err(map_runtimes_err)
}
