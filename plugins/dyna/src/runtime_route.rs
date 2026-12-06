use nacho_contracts::compute::SetSessionComputeReq;
use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, SetThreadRuntimeReq, ThreadRuntimeRes,
};
use nacho_contracts::services;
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
    match call_json::<_, _, ThreadRuntimeRes>(host, RUNTIMES_SERVICE, "get_thread_runtime", &req)
        .await
    {
        Ok(res) => {
            let id = res.runtime_id.trim();
            Ok(if id.is_empty() {
                LOCAL_LOOP_RUNTIME.to_owned()
            } else {
                id.to_owned()
            })
        }
        Err(err) if err.code == "service_not_found" => Ok(LOCAL_LOOP_RUNTIME.to_owned()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn resolve_target_runtime<H: Host + ?Sized>(
    host: &H,
    explicit: Option<&str>,
) -> Result<Option<String>, HostError> {
    let explicit = normalize_runtime(explicit);
    match call_json::<_, _, ListRuntimesRes>(host, RUNTIMES_SERVICE, "list", &Value::Null).await {
        Ok(listed) => {
            if let Some(rt) = explicit {
                if !listed.runtimes.iter().any(|target| target.id == rt) {
                    return Err(HostError::new(
                        "unknown_runtime",
                        format!("runtime '{rt}' is not registered"),
                    ));
                }
                return Ok(Some(rt));
            }
            let default_id = listed.default_runtime_id.trim();
            Ok(Some(if default_id.is_empty() {
                LOCAL_LOOP_RUNTIME.to_owned()
            } else {
                default_id.to_owned()
            }))
        }
        Err(err) if err.code == "service_not_found" => match explicit {
            Some(rt) if rt != LOCAL_LOOP_RUNTIME => Err(HostError::new(
                "runtime_unavailable",
                format!("runtime '{rt}' requires {RUNTIMES_SERVICE}"),
            )),
            _ => Ok(None),
        },
        Err(err) => Err(err),
    }
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    session_runtime: Option<&str>,
    room_runtime: Option<&str>,
) -> Result<(), HostError> {
    let explicit = normalize_runtime(session_runtime).or_else(|| normalize_runtime(room_runtime));
    let Some(target) = resolve_target_runtime(host, explicit.as_deref()).await? else {
        return Ok(());
    };
    set_thread_runtime(host, session_id, &target).await
}

pub(crate) async fn set_session_compute<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    provider_id: Option<String>,
) -> Result<(), HostError> {
    let provider_id = provider_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let req = SetSessionComputeReq {
        session_id: session_id.to_owned(),
        provider_id,
    };
    call_void(host, services::COMPUTE, "set_session_compute", &req).await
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
    match call_void(host, RUNTIMES_SERVICE, "set_thread_runtime", &req).await {
        Ok(()) => Ok(()),
        Err(err) if err.code == "service_not_found" && runtime_id == LOCAL_LOOP_RUNTIME => Ok(()),
        Err(err) => Err(err),
    }
}
