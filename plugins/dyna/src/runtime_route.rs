use nacho_contracts::compute::SetSessionComputeReq;
use nacho_contracts::services;
use serde_json::json;

use crate::host::{Host, HostError, call_void};
use crate::manifest::RUNTIMES_SERVICE;
use crate::models::SessionRecord;

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned)
}

pub(crate) fn resolve_loop_runtime(sess: &SessionRecord, room_runtime: Option<&str>) -> String {
    normalize_runtime(sess.runtime.as_deref())
        .or_else(|| normalize_runtime(room_runtime))
        .unwrap_or_else(|| "local".to_owned())
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
) -> Result<(), HostError> {
    let runtime_id = resolve_loop_runtime(sess, room_runtime);
    set_thread_runtime(host, &sess.id, &runtime_id).await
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
    match host
        .call(
            RUNTIMES_SERVICE,
            "set_thread_runtime",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(err) if err.code == "service_not_found" => Ok(()),
        Err(err) => Err(err),
    }
}
