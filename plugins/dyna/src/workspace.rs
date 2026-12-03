use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::runtime::{
    ListRuntimesRes, METHOD_SANDBOX_ENSURE, SandboxEnsureReq, SandboxEnsureRes,
};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError, call_json};
use crate::manifest::{RUNTIMES_SERVICE, TOPIC_WORKSPACE_PREPARE};
use crate::store;
use crate::wake::{SettleRequest, settle_active_turn};

pub(crate) async fn prepare_or_fail<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str, &str),
) -> Result<bool, HostError> {
    let (room_id, session_id, turn_id) = ids;
    if let Err(err) = ensure_workspace_ready(state, host, room_id, session_id).await {
        let settle_req = SettleRequest {
            room_id: room_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: err.message,
        };
        let _ = settle_active_turn(state, host, settle_req).await?;
        return Ok(false);
    }
    Ok(true)
}

pub(crate) async fn ensure_workspace_ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let Some(runtime_id) = resolve_sandbox_runtime_id(host, session_id).await else {
        return Ok(());
    };
    let Some(sandbox_service) = resolve_runtime_service(host, &runtime_id).await else {
        return Ok(());
    };
    let ensure_req = SandboxEnsureReq {
        session_id: session_id.to_owned(),
    };
    let ensured: SandboxEnsureRes =
        call_json(host, &sandbox_service, METHOD_SANDBOX_ENSURE, &ensure_req).await?;
    if !ensured.ready {
        let detail = ensured
            .detail
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("sandbox is not ready");
        return Err(HostError::new("sandbox_not_ready", detail));
    }
    let box_key = match ensured
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => format!("{}:{id}", ensured.runtime_id),
        None => ensured.runtime_id.clone(),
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
    rt.save(host).await
}

async fn resolve_sandbox_runtime_id<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Option<String> {
    let val = host
        .call(
            RUNTIMES_SERVICE,
            "get_thread_sandbox",
            json!({ "session_id": session_id }),
        )
        .await
        .ok()?;
    val.get("runtime_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "local")
        .map(str::to_owned)
}

async fn resolve_runtime_service<H: Host + ?Sized>(host: &H, runtime_id: &str) -> Option<String> {
    let listed: ListRuntimesRes = call_json(host, RUNTIMES_SERVICE, "list", &Value::Null)
        .await
        .ok()?;
    listed
        .runtimes
        .into_iter()
        .find(|rt| rt.id == runtime_id)
        .map(|rt| rt.service)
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
