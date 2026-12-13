use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::manifest::{
    DEFAULT_CHECKIN_INTERVAL_MS, DEFAULT_ESCALATE_MS, DEFAULT_STALL_MS, DEFAULT_TICK_INTERVAL_MS,
};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinsConfig {
    #[serde(default = "default_stall_ms")]
    pub stall_ms: i64,
    #[serde(default = "default_checkin_interval_ms")]
    pub checkin_interval_ms: i64,
    #[serde(default = "default_escalate_ms")]
    pub escalate_ms: i64,
    #[serde(default = "default_tick_interval_ms")]
    pub tick_interval_ms: u64,
}

impl Default for CheckinsConfig {
    fn default() -> Self {
        Self {
            stall_ms: DEFAULT_STALL_MS,
            checkin_interval_ms: DEFAULT_CHECKIN_INTERVAL_MS,
            escalate_ms: DEFAULT_ESCALATE_MS,
            tick_interval_ms: DEFAULT_TICK_INTERVAL_MS,
        }
    }
}

fn default_stall_ms() -> i64 {
    DEFAULT_STALL_MS
}

fn default_checkin_interval_ms() -> i64 {
    DEFAULT_CHECKIN_INTERVAL_MS
}

fn default_escalate_ms() -> i64 {
    DEFAULT_ESCALATE_MS
}

fn default_tick_interval_ms() -> u64 {
    DEFAULT_TICK_INTERVAL_MS
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinState {
    #[serde(default)]
    pub told_count: u32,
    #[serde(default)]
    pub last_checkin_ms: i64,
    #[serde(default)]
    pub last_escalated_ms: i64,
    #[serde(default)]
    pub escalation_delivered: bool,
    #[serde(default)]
    pub last_progress_seen_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckinTickReq {
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinTickRes {
    pub checkins_sent: u32,
    pub escalations_sent: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckinStatusReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinStatusRes {
    pub session_id: String,
    pub state: CheckinState,
}
