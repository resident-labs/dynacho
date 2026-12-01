use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, decode};
use crate::manifest::ID;

pub(crate) const SERVICE: &str = "service.dyna_responsibilities";
pub(crate) const KIND_CHILD: &str = "child";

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

fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) fn is_job_kind(kind: &str) -> bool {
    matches!(kind, "job" | "shell_job" | "terminal")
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
    let req = json!({
        "plugin_id": ID,
        "session_id": parent_id,
        "kind": KIND_CHILD,
        "id": child_id,
        "label": child_name
    });
    match host.call(SERVICE, "hold", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn progress_child<H: Host + ?Sized>(
    host: &H,
    parent_id: &str,
    child_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "session_id": parent_id,
        "kind": KIND_CHILD,
        "id": child_id
    });
    match host.call(SERVICE, "progress", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn release_child<H: Host + ?Sized>(
    host: &H,
    parent_id: &str,
    child_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "session_id": parent_id,
        "kind": KIND_CHILD,
        "id": child_id
    });
    match host.call(SERVICE, "release", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn transfer_all<H: Host + ?Sized>(
    host: &H,
    from_session_id: &str,
    to_session_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "from_session_id": from_session_id,
        "to_session_id": to_session_id
    });
    match host.call(SERVICE, "transfer", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn list_holds<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Vec<RespHold>, HostError> {
    let req = json!({ "session_id": session_id });
    match host.call(SERVICE, "list", req).await {
        Ok(val) => {
            let res: ListRes = decode(val)?;
            Ok(res.holds)
        }
        Err(err) if is_service_not_found(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}
