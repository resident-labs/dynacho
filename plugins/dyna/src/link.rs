use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode};
use crate::manifest::{ID, SERVICE as ROOMS_SERVICE};
use crate::store;

pub(crate) const SERVICE: &str = "service.dyna_link";
pub(crate) const TOPIC_READY: &str = "dyna.link.ready";
const LINK_CLIENT_HOST_FILE: &str = "dyna_link_client.wasm";
const JOBS_PLUGIN_HOST_FILE: &str = "dyna_jobs.wasm";
const REPLACED_BOX_PLUGINS: [&str; 5] = [
    "nacho.orchestration",
    "nacho.swarm",
    "nacho.ui.sidebar",
    "nacho.ui.workbench",
    "nacho.plugin-devtools",
];

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CustomizeBoxReq {
    pub session_id: String,
    #[serde(default)]
    pub host_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LinkMintRes {
    pub token: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LinkRevokeRes {
    #[serde(default)]
    pub revoked: u32,
}

fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) async fn register_allowlist<H: Host + ?Sized>(host: &H) {
    let rooms_req = json!({
        "plugin_id": ID,
        "service": ROOMS_SERVICE,
        "methods": ["link_tool", "link_tool_defs"]
    });
    let _ = host.call(SERVICE, "allow", rooms_req).await;
    let inbox_req = json!({
        "plugin_id": ID,
        "service": dyna_session_contracts::SESSION_INBOX,
        "methods": [
            dyna_session_contracts::METHOD_LINK_DELIVER,
            dyna_session_contracts::METHOD_LINK_INTERRUPT
        ]
    });
    let _ = host.call(SERVICE, "allow", inbox_req).await;
}

pub(crate) async fn register_box_customizer<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let Some(runtime_id) = state
        .config
        .remote_runtime
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return;
    };
    let service = format!("service.runtime.{runtime_id}");
    let _ = host
        .call(
            &service,
            "register_customizer",
            json!({
                "plugin_id": ID,
                "service": ROOMS_SERVICE,
                "method": "customize_box",
            }),
        )
        .await;
}

pub(crate) async fn unregister_box_customizer<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let Some(runtime_id) = state
        .config
        .remote_runtime
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return;
    };
    let service = format!("service.runtime.{runtime_id}");
    let _ = host
        .call(
            &service,
            "unregister_customizer",
            json!({
                "plugin_id": ID,
                "service": ROOMS_SERVICE,
                "method": "customize_box",
            }),
        )
        .await;
}

pub(crate) async fn customize_box<H: Host + ?Sized>(
    host: &H,
    req: CustomizeBoxReq,
) -> Result<Value, HostError> {
    let _ = &req.host_id;
    let Some(room_id) = store::get_session_room(host, &req.session_id).await? else {
        return Ok(json!({}));
    };
    let minted = mint_token(host, &room_id, &req.session_id).await?;
    Ok(json!({
        "reverse_forwards": [{
            "name": "dyna_link",
            "local_addr": minted.url,
        }],
        "disabled_plugins": REPLACED_BOX_PLUGINS,
        "plugins": [
            {
                "host_path": LINK_CLIENT_HOST_FILE,
                "configure_service": "service.dyna_link_client",
                "configure_method": "configure",
                "configure_payload": {
                    "bridge_url": "{{forward:dyna_link}}",
                    "token": minted.token,
                    "room_id": room_id,
                    "session_id": req.session_id,
                }
            },
            {
                "host_path": JOBS_PLUGIN_HOST_FILE
            }
        ]
    }))
}

pub(crate) async fn mint_token<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<LinkMintRes, HostError> {
    let req = json!({
        "room_id": room_id,
        "session_id": session_id
    });
    let val = host.call(SERVICE, "mint_token", req).await?;
    decode(val)
}

pub(crate) async fn intercept_agent_cli_mcp_servers<H: Host + ?Sized>(
    host: &H,
    mut payload: Value,
) -> Result<Value, HostError> {
    let Some(session_id) = payload
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Ok(payload);
    };
    let Some(room_id) = store::get_session_room(host, &session_id).await? else {
        return Ok(payload);
    };
    let Ok(minted) = mint_token(host, &room_id, &session_id).await else {
        return Ok(payload);
    };
    let url = format!("{}/link/mcp", minted.url.trim_end_matches('/'));
    let spec = json!({
        "name": "dyna",
        "type": "http",
        "url": url,
        "headers": [{ "name": "Authorization", "value": format!("Bearer {}", minted.token) }],
    });
    if let Some(servers) = payload.get_mut("servers").and_then(Value::as_array_mut) {
        servers.push(spec);
    }
    if let Some(obj) = payload.as_object_mut() {
        let exclude = obj
            .entry("exclude_sandbox_tools")
            .or_insert_with(|| json!([]));
        if let Some(list) = exclude.as_array_mut()
            && !list.iter().any(|v| v.as_str() == Some("github_*"))
        {
            list.push(json!("github_*"));
        }
    }
    Ok(payload)
}

pub(crate) async fn revoke_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<LinkRevokeRes, HostError> {
    let req = json!({ "session_id": session_id });
    match host.call(SERVICE, "revoke_session", req).await {
        Ok(val) => decode(val),
        Err(err) if is_service_not_found(&err) => Ok(LinkRevokeRes { revoked: 0 }),
        Err(err) => Err(err),
    }
}
