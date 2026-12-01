use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};
use crate::manifest::{ID, SERVICE as ROOMS_SERVICE};

pub(crate) const SERVICE: &str = "service.dyna_link";
pub(crate) const TOPIC_READY: &str = "dyna.link.ready";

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
    let req = json!({
        "plugin_id": ID,
        "service": ROOMS_SERVICE,
        "methods": ["link_tool", "link_pre_model", "link_tool_defs"]
    });
    let _ = host.call(SERVICE, "allow", req).await;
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
