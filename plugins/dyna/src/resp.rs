use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, decode};
use crate::manifest::ID;

pub(crate) const TOPIC_REQUEST: &str = "dyna.responsibilities.request";
pub(crate) const KIND_CHILD: &str = "child";
pub(crate) const KIND_JOB: &str = "job";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RespHold {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Deserialize)]
struct ListRes {
    #[serde(default)]
    holds: Vec<RespHold>,
}

pub(crate) fn is_job_kind(kind: &str) -> bool {
    matches!(kind, KIND_JOB | "shell_job" | "terminal")
}

pub(crate) fn is_owner_kind(kind: &str) -> bool {
    matches!(kind, "owner_question" | "owner_op")
}

pub(crate) async fn hold_child<H: Host + ?Sized>(
    host: &H,
    parent_id: &str,
    child_id: &str,
    child_name: &str,
) -> Result<(), HostError> {
    hold(host, parent_id, KIND_CHILD, child_id, child_name).await
}

pub(crate) async fn hold<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    id: &str,
    label: &str,
) -> Result<(), HostError> {
    let req = json!({
        "method": "hold",
        "params": { "plugin_id": ID, "session_id": session_id, "kind": kind, "id": id, "label": label }
    });
    host.emit_intercept(TOPIC_REQUEST, req).await?;
    Ok(())
}

pub(crate) async fn progress_child<H: Host + ?Sized>(
    host: &H,
    parent_id: &str,
    child_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "method": "progress",
        "params": {
            "session_id": parent_id,
            "kind": KIND_CHILD,
            "id": child_id
        }
    });
    host.emit_intercept(TOPIC_REQUEST, req).await?;
    Ok(())
}

pub(crate) async fn release_child<H: Host + ?Sized>(
    host: &H,
    parent_id: &str,
    child_id: &str,
) -> Result<(), HostError> {
    release(host, parent_id, KIND_CHILD, child_id).await
}

pub(crate) async fn release<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    id: &str,
) -> Result<(), HostError> {
    let _ = request_release(host, session_id, kind, id).await?;
    Ok(())
}

#[derive(Deserialize)]
struct ReleaseAck {
    #[serde(rename = "released")]
    _released: bool,
}

pub(crate) async fn release_job_confirmed<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    id: &str,
) -> Result<(), HostError> {
    let _: ReleaseAck = decode(request_release(host, session_id, KIND_JOB, id).await?)?;
    Ok(())
}

async fn request_release<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    kind: &str,
    id: &str,
) -> Result<serde_json::Value, HostError> {
    let req = json!({
        "method": "release",
        "params": { "session_id": session_id, "kind": kind, "id": id }
    });
    host.emit_intercept(TOPIC_REQUEST, req).await
}

pub(crate) async fn discard_job_holds<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    for hold in list_holds(host, session_id).await? {
        if is_job_kind(&hold.kind) {
            release(host, session_id, &hold.kind, &hold.id).await?;
        }
    }
    Ok(())
}

pub(crate) async fn transfer_non_jobs<H: Host + ?Sized>(
    host: &H,
    from_session_id: &str,
    to_session_id: &str,
) -> Result<(), HostError> {
    let mut kinds: Vec<_> = list_holds(host, from_session_id)
        .await?
        .into_iter()
        .filter(|hold| !is_job_kind(&hold.kind))
        .map(|hold| hold.kind)
        .collect();
    if kinds.is_empty() {
        return Ok(());
    }
    kinds.sort_unstable();
    kinds.dedup();
    let req = json!({
        "method": "transfer",
        "params": {
            "from_session_id": from_session_id,
            "to_session_id": to_session_id,
            "kinds": kinds
        }
    });
    host.emit_intercept(TOPIC_REQUEST, req).await?;
    Ok(())
}

pub(crate) async fn list_holds<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Vec<RespHold>, HostError> {
    let req = json!({
        "method": "list",
        "params": { "session_id": session_id }
    });
    let val = host.emit_intercept(TOPIC_REQUEST, req).await?;
    let res: ListRes = decode(val)?;
    Ok(res.holds)
}
