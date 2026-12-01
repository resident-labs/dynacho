use std::collections::{BTreeMap, HashMap};

use dyna_room::address::parse_address;
pub(crate) use dyna_room::api::{EntryDelivery, FeedEntry, SessionBehavior, SessionRecord};
use dyna_room::route::Endpoint;
use dyna_room::tree::Tree;
use dyna_room::types::{Delivery, ReplyChannel, RoomId, SessionId, SessionState};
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
