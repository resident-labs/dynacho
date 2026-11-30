use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GOAL_TEXT_LIMIT: usize = 300;
pub const GOAL_ITEM_TEXT_LIMIT: usize = 160;
pub const GOAL_DETAIL_LIMIT: usize = 16_000;
pub const CLIENT_ID_LIMIT: usize = 64;
pub const GOAL_LIST_LIMIT: usize = 200;
pub const GOAL_JOURNAL_LIMIT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    #[default]
    Active,
    Done,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalItemState {
    #[default]
    Open,
    Done,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalItem {
    pub number: u32,
    #[serde(default)]
    pub parent: u32,
    pub text: String,
    #[serde(default)]
    pub state: GoalItemState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalOrigin {
    pub caller: String,
    pub client_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: String,
    pub number: u64,
    pub room_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub text: String,
    pub done_when: String,
    #[serde(default)]
    pub state: GoalState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folded_goal: String,
    #[serde(default)]
    pub folded_item: u32,
    #[serde(default)]
    pub items: Vec<GoalItem>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<GoalOrigin>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomGoals {
    #[serde(default)]
    pub next_number: u64,
    #[serde(default)]
    pub goals: Vec<GoalRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalJournalEntry {
    pub text: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct GoalJournal {
    #[serde(default)]
    pub entries: Vec<GoalJournalEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetGoalReq {
    pub room_id: String,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub done_when: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetGoalRes {
    pub goal: GoalRecord,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ItemGoalReq {
    pub room_id: String,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub item: Option<u32>,
    #[serde(default)]
    pub parent: Option<u32>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub state: Option<GoalItemState>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemGoalRes {
    pub item: GoalItem,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DoneGoalReq {
    pub room_id: String,
    #[serde(default)]
    pub goal: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub drop: bool,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JournalGoalReq {
    pub room_id: String,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalGoalRes {
    pub entries: Vec<GoalJournalEntry>,
    pub older: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListGoalsReq {
    pub room_id: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListGoalsRes {
    pub goals: Vec<GoalRecord>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionRecord {
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionSummary {
    pub session: RoomSessionRecord,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListSessionsRes {
    #[serde(default)]
    pub sessions: Vec<RoomSessionSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TransferredHold {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TransferredEvent {
    pub to_session_id: String,
    #[serde(default)]
    pub holds: Vec<TransferredHold>,
}
