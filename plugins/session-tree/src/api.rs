use std::collections::BTreeMap;

use dyna_session_contracts::{
    GetNodeReq, ListNodesReq, ListNodesRes, METHOD_GET_NODE, METHOD_LIST_NODES, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::session::{ListSessionsRes, SessionMeta};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{DEFAULT_SCOPE, SERVICE};

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        METHOD_GET_NODE => encode(&get_node(host, decode(input)?).await?),
        METHOD_LIST_NODES => encode(&list_nodes(host, decode_or_default(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

fn decode_or_default<T: serde::de::DeserializeOwned + Default>(
    value: Value,
) -> Result<T, HostError> {
    if value.is_null() {
        return Ok(T::default());
    }
    decode(value)
}

async fn load_sessions<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, SessionMeta>, HostError> {
    let res: ListSessionsRes =
        call_json(host, services::SESSION, "list_sessions", &json!({})).await?;
    Ok(res
        .sessions
        .into_iter()
        .map(|meta| (meta.id.clone(), meta))
        .collect())
}

async fn get_node<H: Host + ?Sized>(
    host: &H,
    req: GetNodeReq,
) -> Result<SessionTreeNode, HostError> {
    let sessions = load_sessions(host).await?;
    build_node(&sessions, &req.session_id).ok_or_else(|| {
        HostError::new(
            "session_not_found",
            format!("session '{}' not found", req.session_id),
        )
    })
}

async fn list_nodes<H: Host + ?Sized>(
    host: &H,
    req: ListNodesReq,
) -> Result<ListNodesRes, HostError> {
    if let Some(scope) = req.scope_id.as_deref()
        && scope != DEFAULT_SCOPE
    {
        return Ok(ListNodesRes { nodes: Vec::new() });
    }
    let sessions = load_sessions(host).await?;
    let nodes = sessions
        .keys()
        .filter_map(|id| build_node(&sessions, id))
        .collect();
    Ok(ListNodesRes { nodes })
}

fn build_node(
    sessions: &BTreeMap<String, SessionMeta>,
    session_id: &str,
) -> Option<SessionTreeNode> {
    let meta = sessions.get(session_id)?;
    let parent_id = meta
        .parent_session_id
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let mut ancestors = Vec::new();
    let mut cur = parent_id.as_deref();
    while let Some(parent) = cur {
        if parent == session_id || ancestors.iter().any(|seen| seen == parent) {
            break;
        }
        ancestors.push(parent.to_owned());
        cur = sessions
            .get(parent)
            .and_then(|m| m.parent_session_id.as_deref())
            .filter(|p| !p.is_empty());
    }
    let children: Vec<String> = sessions
        .values()
        .filter(|m| m.parent_session_id.as_deref() == Some(session_id))
        .map(|m| m.id.clone())
        .collect();
    Some(SessionTreeNode {
        session_id: session_id.to_owned(),
        scope_id: DEFAULT_SCOPE.to_owned(),
        parent_id,
        ancestors,
        children,
    })
}
