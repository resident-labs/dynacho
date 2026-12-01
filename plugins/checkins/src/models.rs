use serde::{Deserialize, Serialize};

use crate::manifest::{
    DEFAULT_CHECKIN_INTERVAL_MS, DEFAULT_ESCALATE_MS, DEFAULT_STALL_MS, DEFAULT_TICK_INTERVAL_MS,
};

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
    pub last_progress_seen_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TickReq {
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickRes {
    pub checkins_sent: u32,
    pub escalations_sent: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusRes {
    pub session_id: String,
    pub state: CheckinState,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RespHold {
    #[serde(default)]
    pub last_progress_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListHoldsRes {
    #[serde(default)]
    pub holds: Vec<RespHold>,
}
