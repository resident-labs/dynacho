use std::collections::{BTreeMap, HashMap};

use dyna_room::checkin::{FailureRecord, GoalSnapshot, ReportRecord};
use dyna_room::route::Endpoint;
use dyna_room::tree::{Node, Tree};
use dyna_room::types::{
    BoxState, BoxWant, Delivery, Hold, PendingReason, PostCreated, Principal, ReplyChannel,
    RoomId, SessionId, SessionState, Surface,
};
use nacho_contracts::llm::{ImageAttachment, ModelConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomsConfig {
    #[serde(default)]
    pub bridge_addr: Option<String>,
    #[serde(default)]
    pub model_config: Option<ModelConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoomMeta {
    pub id: RoomId,
    pub name: String,
    pub root_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub feed_seq: u64,
    #[serde(default)]
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionRecord {
    pub id: SessionId,
    pub room_id: RoomId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub state: SessionState,
    #[serde(default)]
    pub box_state: BoxState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason: Option<PendingReason>,
    #[serde(default)]
    pub box_want: BoxWant,
    #[serde(default)]
    pub is_workflow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalSnapshot>,
    #[serde(default)]
    pub created_at_ms: i64,
}

impl SessionRecord {
    pub(crate) fn to_node(&self) -> Node {
        Node {
            id: self.id.clone(),
            parent: self.parent.clone(),
            host: self.host.clone(),
        }
    }

    pub(crate) fn to_endpoint(&self) -> Endpoint {
        Endpoint {
            id: self.id.clone(),
            name: self.name.clone(),
            parent: self.parent.clone(),
            state: self.state,
            box_state: self.box_state,
            pending_reason: self.pending_reason,
            box_want: self.box_want,
            is_workflow: self.is_workflow,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomTree {
    #[serde(default)]
    pub sessions: BTreeMap<SessionId, SessionRecord>,
}

impl RoomTree {
    pub(crate) fn tree(&self) -> Tree {
        let open_nodes = self
            .sessions
            .values()
            .filter(|s| s.state != SessionState::Closed)
            .map(SessionRecord::to_node);
        Tree::new(open_nodes)
    }

    pub(crate) fn endpoints(&self) -> HashMap<SessionId, Endpoint> {
        self.sessions
            .values()
            .map(|s| (s.id.clone(), s.to_endpoint()))
            .collect()
    }

    pub(crate) fn name_map(&self) -> HashMap<String, SessionId> {
        self.sessions
            .values()
            .filter(|s| s.state != SessionState::Closed)
            .map(|s| (s.name.clone(), s.id.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActiveTurn {
    pub turn_id: String,
    pub started_at_ms: i64,
    #[serde(default)]
    pub post_ids: Vec<String>,
    #[serde(default)]
    pub ended_posts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionRuntime {
    #[serde(default)]
    pub open_deliveries: Vec<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<ActiveTurn>,
    #[serde(default)]
    pub replies_owed: Vec<ReplyChannel>,
    #[serde(default)]
    pub holds: Vec<Hold>,
    #[serde(default)]
    pub report: ReportRecord,
    #[serde(default)]
    pub failure: FailureRecord,
    #[serde(default)]
    pub last_activity_ms: i64,
    #[serde(default)]
    pub box_changed_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_context: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeTokenRecord {
    pub room_id: RoomId,
    pub session_id: SessionId,
    #[serde(default)]
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FeedEntry {
    pub id: String,
    pub seq: u64,
    pub from: Principal,
    pub surface: Surface,
    pub post: PostCreated,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SteerItem {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreModelMessage {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreModelPayload {
    pub session_id: String,
    pub turn_id: u64,
    pub step: u32,
    #[serde(default)]
    pub append: Vec<PreModelMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgePreModelRes {
    #[serde(default)]
    pub append: Vec<PreModelMessage>,
}
