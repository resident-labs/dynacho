use std::collections::{BTreeMap, HashMap};

use dyna_room::address::parse_address;
use dyna_room::route::Endpoint;
use dyna_room::tree::{Node, Tree};
use dyna_room::types::{
    BoxState, BoxWant, Delivery, PendingReason, PostCreated, Principal, ReplyChannel, RoomId,
    SessionId, SessionState, Surface,
};
use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use nacho_contracts::llm::{ImageAttachment, ModelConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomsConfig {
    #[serde(default)]
    pub model_config: Option<ModelConfig>,
    #[serde(default)]
    pub remote_runtime: Option<String>,
    #[serde(default)]
    pub owner_utc_offset_minutes: i32,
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
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionBehavior {
    #[serde(default)]
    pub parent_only_messaging: bool,
    #[serde(default)]
    pub isolated_context: bool,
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
    #[serde(flatten)]
    pub behavior: SessionBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_budget: Option<u32>,
    #[serde(default)]
    pub created_at_ms: i64,
}

impl SessionRecord {
    pub(crate) fn has_handler(&self) -> bool {
        self.handler_service
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    }

    pub(crate) fn is_handler_managed(&self) -> bool {
        self.has_handler() || self.behavior.parent_only_messaging
    }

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
            parent_only_messaging: self.behavior.parent_only_messaging,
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

    pub(crate) fn mention_names(&self, from: &str, mentions: &[String]) -> Vec<String> {
        let (tree, names) = (self.tree(), self.name_map());
        let mut out = Vec::new();
        for mention in mentions {
            let bare = mention.strip_prefix('@').unwrap_or(mention);
            let ids = parse_address(&format!("@{bare}"))
                .map(|address| tree.resolve(from, &address, &names).0)
                .unwrap_or_default();
            if ids.is_empty() {
                out.push(bare.to_owned());
            }
            out.extend(
                ids.iter()
                    .filter_map(|id| self.sessions.get(id))
                    .map(|s| s.name.clone()),
            );
        }
        out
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
    pub start_feed_seq: u64,
    #[serde(default)]
    pub parked: bool,
    #[serde(default)]
    pub steps_completed: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionRuntime {
    #[serde(default)]
    pub watermark: u64,
    #[serde(default)]
    pub last_log_seq: u64,
    #[serde(default)]
    pub open_deliveries: Vec<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<ActiveTurn>,
    #[serde(default)]
    pub replies_owed: Vec<ReplyChannel>,
    #[serde(default)]
    pub last_activity_ms: i64,
    #[serde(default)]
    pub box_changed_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_context: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_steers: Vec<SteerItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pre_model: Option<PreModelDelivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreModelDelivery {
    pub turn_id: u64,
    pub step: u32,
    pub append: Vec<PreModelMessage>,
}

impl PreModelDelivery {
    pub(crate) fn answers(&self, payload: &PreModelPayload) -> bool {
        self.turn_id == payload.turn_id && self.step == payload.step
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FeedEntry {
    pub id: String,
    pub seq: u64,
    pub from: Principal,
    pub surface: Surface,
    pub post: PostCreated,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliveries: Vec<EntryDelivery>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end_turn: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EntryDelivery {
    pub to: Principal,
    pub surface: Surface,
    pub reply: ReplyChannel,
    pub wake: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meant_for: Option<SessionId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl EntryDelivery {
    pub(crate) fn wake(to: &str, surface: Surface, reply: ReplyChannel) -> Self {
        Self {
            to: Principal::session(to),
            surface,
            reply,
            wake: true,
            meant_for: None,
            why: String::new(),
        }
    }
}

impl From<Delivery> for EntryDelivery {
    fn from(d: Delivery) -> Self {
        Self {
            to: d.to,
            surface: d.surface,
            reply: d.reply,
            wake: d.wake,
            meant_for: d.meant_for,
            why: d.why,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SteerItem {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgePreModelRes {
    #[serde(default)]
    pub append: Vec<PreModelMessage>,
}
