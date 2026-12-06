use nacho_contracts::compute::{ComputeEnsureReq, ComputeEnsureRes, ComputeSessionReq};
use nacho_contracts::services;
use serde_json::json;

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::TOPIC_WORKSPACE_PREPARE;
use crate::runtime_route::{LOCAL_LOOP_RUNTIME, effective_loop_runtime};
use crate::store;

pub(crate) async fn ensure_workspace_ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    if effective_loop_runtime(host, session_id).await? != LOCAL_LOOP_RUNTIME {
        return Ok(());
    }
    let ensure_req = ComputeEnsureReq {
        session_id: session_id.to_owned(),
        min_tier: None,
        required_capabilities: Vec::new(),
    };
    let ensured: ComputeEnsureRes = call_json(host, services::COMPUTE, "ensure", &ensure_req)
        .await
        .map_err(|err| {
            if err.code == "service_not_found" {
                HostError::new("compute_unavailable", "no compute service is available")
            } else {
                err
            }
        })?;
    let provider_id = ensured.provider_id.trim();
    if provider_id.is_empty() || provider_id.eq_ignore_ascii_case(LOCAL_LOOP_RUNTIME) {
        return Err(HostError::new(
            "compute_unavailable",
            "session requires a remote compute provider",
        ));
    }
    let box_key = match ensured
        .generation
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(gen_id) => format!("{provider_id}:{gen_id}"),
        None => provider_id.to_owned(),
    };
    {
        let rt = load_session(state, host, room_id, session_id).await?;
        if rt.value.prepared_box.as_deref() == Some(box_key.as_str()) {
            return Ok(());
        }
    }
    let session_name = session_name_in_room(host, room_id, session_id).await;
    let payload = json!({
        "session_id": session_id,
        "room_id": room_id,
        "session_name": session_name,
    });
    let _ = host
        .emit_intercept(TOPIC_WORKSPACE_PREPARE, payload)
        .await?;
    let mut rt = load_session(state, host, room_id, session_id).await?;
    rt.value.prepared_box = Some(box_key);
    rt.save(host).await?;
    Ok(())
}

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let loop_runtime = effective_loop_runtime(host, session_id).await?;
    if loop_runtime != LOCAL_LOOP_RUNTIME {
        return Err(HostError::new(
            "remote_compute_clear_unsupported",
            format!("remote compute disposal is not supported for '{loop_runtime}' loop sessions"),
        ));
    }
    let request = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    call_void(host, services::COMPUTE, "clear", &request).await
}

async fn session_name_in_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> String {
    store::get_tree(host, room_id)
        .await
        .ok()
        .flatten()
        .and_then(|tree| tree.sessions.get(session_id).map(|s| s.name.clone()))
        .unwrap_or_else(|| session_id.to_owned())
}
