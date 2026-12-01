use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn default_metadata() -> Value {
    json!({})
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldRecord {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub owner_plugin: String,
    pub session_id: String,
    #[serde(default)]
    pub label: String,
    pub created_at_ms: i64,
    pub last_progress_at_ms: i64,
    #[serde(default = "default_metadata")]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldReq {
    pub plugin_id: String,
    pub session_id: String,
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldRes {
    pub hold: HoldRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseReq {
    pub session_id: String,
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRes {
    pub released: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressReq {
    pub session_id: String,
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressRes {
    pub updated: bool,
    pub last_progress_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListReq {
    pub session_id: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListRes {
    pub holds: Vec<HoldRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HolderOfReq {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HolderOfRes {
    pub hold: Option<HoldRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReq {
    pub from_session_id: String,
    pub to_session_id: String,
    #[serde(default)]
    pub kinds: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRes {
    pub transferred: Vec<HoldRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferHookPayload {
    pub from_session_id: String,
    pub to_session_id: String,
    pub holds: Vec<HoldRecord>,
    #[serde(default)]
    pub veto: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferredEvent {
    pub from_session_id: String,
    pub to_session_id: String,
    pub holds: Vec<HoldRecord>,
}
