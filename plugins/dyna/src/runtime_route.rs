use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, SetThreadRuntimeReq, ThreadRuntimeRes,
};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::RUNTIMES_SERVICE;

pub(crate) const LOCAL_LOOP_RUNTIME: &str = "local";

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned)
}

pub(crate) async fn effective_loop_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<String, HostError> {
    let req = GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    let res: ThreadRuntimeRes =
        call_json(host, RUNTIMES_SERVICE, "get_thread_runtime", &req)
            .await
            .map_err(|err| {
                if err.code == "service_not_found" {
                    HostError::new(
                        "runtime_unavailable",
                        format!("{RUNTIMES_SERVICE} is unavailable"),
                    )
                } else {
                    err
                }
            })?;
    let id = res.runtime_id.trim();
    if id.is_empty() {
        return Err(HostError::new(
            "runtime_unavailable",
            "session has no resolved loop runtime",
        ));
    }
    Ok(id.to_owned())
}

pub(crate) async fn resolve_target_runtime<H: Host + ?Sized>(
    host: &H,
    explicit: Option<&str>,
) -> Result<String, HostError> {
    let explicit = normalize_runtime(explicit);
    let listed: ListRuntimesRes = call_json(host, RUNTIMES_SERVICE, "list", &Value::Null)
        .await
        .map_err(|err| {
            if err.code == "service_not_found" {
                HostError::new(
                    "runtime_unavailable",
                    format!("{RUNTIMES_SERVICE} is unavailable"),
                )
            } else {
                err
            }
        })?;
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
        .map_err(|err| {
            if err.code == "service_not_found" {
                HostError::new(
                    "runtime_unavailable",
                    format!("{RUNTIMES_SERVICE} is unavailable"),
                )
            } else {
                err
            }
        })
}
