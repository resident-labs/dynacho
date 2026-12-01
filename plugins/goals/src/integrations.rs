use std::collections::BTreeSet;

use dyna_room::tree::{Node, Tree};
use serde_json::json;

use crate::domain::RoomTreeSnapshot;
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, LINK_SERVICE, RESP_SERVICE, ROOMS_SERVICE, SERVICE};
use crate::models::ListSessionsRes;

pub(crate) fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) fn hold_id(room_id: &str, goal_id: &str) -> String {
    format!("{room_id}:{goal_id}")
}

pub(crate) async fn register_link_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ["link_goal"]
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
}

pub(crate) async fn load_room_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<RoomTreeSnapshot>, HostError> {
    let req = json!({ "room_id": room_id });
    let res = match call_json::<_, _, ListSessionsRes>(host, ROOMS_SERVICE, "list_sessions", &req)
        .await
    {
        Ok(r) => r,
        Err(err) if is_service_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut nodes = Vec::with_capacity(res.sessions.len());
    let mut inactive = BTreeSet::new();
    for entry in res.sessions {
        if entry.session.state != "open" {
            inactive.insert(entry.session.id.clone());
        }
        nodes.push(Node {
            id: entry.session.id,
            parent: entry.session.parent,
            host: String::new(),
        });
    }
    Ok(Some(RoomTreeSnapshot {
        tree: Tree::new(nodes),
        inactive,
    }))
}

pub(crate) async fn resp_hold<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_id: &str,
    goal_id: &str,
    label: &str,
) -> Result<(), HostError> {
    let req = json!({
        "plugin_id": ID,
        "session_id": session_id,
        "kind": "goal",
        "id": hold_id(room_id, goal_id),
        "label": label,
        "metadata": { "room_id": room_id, "goal_id": goal_id }
    });
    match host.call(RESP_SERVICE, "hold", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn resp_progress<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_id: &str,
    goal_id: &str,
    label: Option<&str>,
) -> Result<(), HostError> {
    let mut req = json!({
        "session_id": session_id,
        "kind": "goal",
        "id": hold_id(room_id, goal_id)
    });
    if let Some(l) = label {
        req["label"] = json!(l);
    }
    match host.call(RESP_SERVICE, "progress", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn resp_release<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_id: &str,
    goal_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "session_id": session_id,
        "kind": "goal",
        "id": hold_id(room_id, goal_id)
    });
    match host.call(RESP_SERVICE, "release", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn resp_holder<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    goal_id: &str,
) -> Result<Option<String>, HostError> {
    let req = json!({ "kind": "goal", "id": hold_id(room_id, goal_id) });
    let res = host.call(RESP_SERVICE, "holder_of", req).await?;
    Ok(res
        .pointer("/hold/session_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned))
}
