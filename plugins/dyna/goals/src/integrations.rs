use std::collections::BTreeMap;

use dyna_session_contracts::{ListNodesReq, ListNodesRes, METHOD_LIST_NODES, SESSION_TREE};
use serde_json::json;

use crate::domain::TreeSnapshot;
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, RESP_SERVICE};

pub(crate) fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) fn hold_id(room_id: &str, goal_id: &str) -> String {
    format!("{room_id}:{goal_id}")
}

pub(crate) async fn load_tree<H: Host + ?Sized>(
    host: &H,
    scope_id: &str,
) -> Result<Option<TreeSnapshot>, HostError> {
    let req = ListNodesReq {
        scope_id: (!scope_id.is_empty()).then(|| scope_id.to_owned()),
        ..ListNodesReq::default()
    };
    let res = match call_json::<_, _, ListNodesRes>(host, SESSION_TREE, METHOD_LIST_NODES, &req)
        .await
    {
        Ok(r) => r,
        Err(err) if is_service_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut nodes = BTreeMap::new();
    for node in res.nodes {
        nodes.insert(node.session_id.clone(), node);
    }
    Ok(Some(TreeSnapshot { nodes }))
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
