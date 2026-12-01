use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkConfig {
    #[serde(default)]
    pub bind_addr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkCallReq {
    pub service: String,
    pub method: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub applied: Option<AppliedStep>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedStep {
    pub turn_id: u64,
    pub step: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointRes {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintTokenReq {
    pub room_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintTokenRes {
    pub token: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeSessionReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeSessionRes {
    pub revoked: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowReq {
    pub plugin_id: String,
    pub service: String,
    #[serde(default)]
    pub methods: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowRes {
    pub allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TokenRecord {
    pub room_id: String,
    pub session_id: String,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AllowRecord {
    pub service: String,
    pub owner_plugin: String,
    #[serde(default)]
    pub methods: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PluginDeactivatedEvent {
    pub plugin_id: String,
}
