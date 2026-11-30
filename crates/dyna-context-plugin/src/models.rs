use serde::{Deserialize, Serialize};

fn default_time_bucket_minutes() -> u32 {
    10
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSection {
    pub plugin_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptPayload {
    pub session_id: String,
    #[serde(default)]
    pub sections: Vec<SystemPromptSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileEntry {
    pub name: String,
    #[serde(default)]
    pub taste: u8,
    #[serde(default)]
    pub diagnostics: u8,
    #[serde(default)]
    pub intelligence: u8,
    #[serde(default)]
    pub cost: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default)]
    pub owner_utc_offset_minutes: i32,
    #[serde(default = "default_time_bucket_minutes")]
    pub time_bucket_minutes: u32,
    #[serde(default)]
    pub max_depth: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            owner_utc_offset_minutes: 0,
            time_bucket_minutes: default_time_bucket_minutes(),
            max_depth: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetProfilesReq {
    pub profiles: Vec<ProfileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetProfilesRes {
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShowReq {
    pub session_id: String,
    #[serde(default)]
    pub section: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedSection {
    pub key: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowRes {
    pub sections: Vec<RenderedSection>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionRoomRes {
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub state: String,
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

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HoldItem {
    pub id: String,
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HoldListRes {
    #[serde(default)]
    pub holds: Vec<HoldItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PoolAccountView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub window_label: Option<String>,
    #[serde(default)]
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub elapsed_percent: Option<f64>,
    #[serde(default)]
    pub idle: Option<bool>,
}
