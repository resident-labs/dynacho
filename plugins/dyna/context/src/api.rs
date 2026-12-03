use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::base::{self, Role, SessionFacts};
use crate::host::{Host, HostError, call_json, decode, encode};
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use crate::manifest::ID;
use crate::manifest::SERVICE;
use crate::models::{ContextConfig, SystemPromptPayload};
use crate::store;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) async fn drop_old_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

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
        "set_config" => {
            let config: ContextConfig = decode(input)?;
            store::save_config(host, &config).await?;
            encode(&config)
        }
        "owner_clock" => {
            let config = store::load_config(host).await;
            Ok(json!({ "owner_utc_offset_minutes": config.owner_utc_offset_minutes }))
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {SERVICE}.{other}"),
        )),
    }
}

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(input)?;
    if let Some(facts) = fetch_session_facts(host, &payload.session_id).await {
        let config = store::load_config(host).await;
        payload.base = base::render(&facts, config.max_depth);
        payload.sections.retain(|section| section.id != "nacho.projects");
    }
    encode(&payload)
}

async fn fetch_session_facts<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Option<SessionFacts> {
    let req = GetNodeReq {
        session_id: session_id.to_owned(),
    };
    let node: SessionTreeNode = call_json(host, SESSION_TREE, METHOD_GET_NODE, &req)
        .await
        .ok()?;
    let parent = match node.parent_id.as_deref() {
        Some(parent_id) => {
            let preq = GetNodeReq {
                session_id: parent_id.to_owned(),
            };
            call_json::<_, _, SessionTreeNode>(host, SESSION_TREE, METHOD_GET_NODE, &preq)
                .await
                .ok()
                .and_then(|p| p.name)
                .unwrap_or_else(|| parent_id.to_owned())
        }
        None => "owner".to_owned(),
    };
    let has_children = node.has_children || !node.children.is_empty();
    let role = match (node.parent_id.is_some(), has_children) {
        (false, _) => Role::Root,
        (true, true) => Role::Lead,
        (true, false) => Role::Worker,
    };
    let room = node
        .scope_name
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| node.scope_id.clone());
    Some(SessionFacts {
        role,
        name: node.name.unwrap_or_else(|| session_id.to_owned()),
        id: session_id.to_owned(),
        room,
        room_id: node.scope_id,
        parent,
        depth: node.ancestors.len(),
    })
}
