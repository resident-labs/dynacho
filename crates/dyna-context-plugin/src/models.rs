pub use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default)]
    pub owner_utc_offset_minutes: i32,
    #[serde(default)]
    pub max_depth: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionRoomRes {
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomMeta {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionSummary {
    pub session: RoomSessionRecord,
    #[serde(default)]
    pub depth: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomListSessionsRes {
    #[serde(default)]
    pub sessions: Vec<RoomSessionSummary>,
}
