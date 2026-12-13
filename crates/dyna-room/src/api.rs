use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::address::parse_address;
use crate::route::Endpoint;
use crate::settle::NoticeKind;
use crate::tree::{Node, Tree};
use crate::types::{
    AttachmentRef, BoxState, BoxWant, Conversation, Delivery, PendingReason, PostCreated,
    Principal, ReplyChannel, RoomId, SessionId, SessionState, Surface, default_true,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionBehavior {
    #[serde(default)]
    pub parent_only_messaging: bool,
    #[serde(default)]
    pub isolated_context: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: SessionId,
    pub room_id: RoomId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    #[serde(default)]
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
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
    pub fn has_handler(&self) -> bool {
        self.handler_service
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    }

    pub fn is_handler_managed(&self) -> bool {
        self.has_handler() || self.behavior.parent_only_messaging
    }

    pub fn to_node(&self) -> Node {
        Node {
            id: self.id.clone(),
            parent: self.parent.clone(),
            host: self.host.clone(),
        }
    }

    pub fn to_endpoint(&self) -> Endpoint {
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
pub struct RoomTree {
    #[serde(default)]
    pub sessions: BTreeMap<SessionId, SessionRecord>,
}

impl RoomTree {
    pub fn tree(&self) -> Tree {
        let open_nodes = self
            .sessions
            .values()
            .filter(|s| s.state != SessionState::Closed)
            .map(SessionRecord::to_node);
        Tree::new(open_nodes)
    }

    pub fn endpoints(&self) -> HashMap<SessionId, Endpoint> {
        self.sessions
            .values()
            .map(|s| (s.id.clone(), s.to_endpoint()))
            .collect()
    }

    pub fn mention_names(&self, from: &str, mentions: &[String]) -> Vec<String> {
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

    pub fn name_map(&self) -> HashMap<String, SessionId> {
        self.sessions
            .values()
            .filter(|s| s.state != SessionState::Closed)
            .map(|s| (s.name.clone(), s.id.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedEntry {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_kind: Option<NoticeKind>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_exported_paths: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

impl FeedEntry {
    pub fn is_room_feed(&self) -> bool {
        self.surface != Surface::Dm && matches!(self.post.home, Conversation::Feed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryDelivery {
    pub to: Principal,
    pub surface: Surface,
    pub reply: ReplyChannel,
    pub wake: bool,
    #[serde(default = "default_true")]
    pub immediate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meant_for: Option<SessionId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl EntryDelivery {
    pub fn wake(to: &str, surface: Surface, reply: ReplyChannel) -> Self {
        Self::wake_with_timing(to, surface, reply, true)
    }

    pub fn batched_wake(to: &str, surface: Surface, reply: ReplyChannel) -> Self {
        Self::wake_with_timing(to, surface, reply, false)
    }

    pub fn wake_with_timing(
        to: &str,
        surface: Surface,
        reply: ReplyChannel,
        immediate: bool,
    ) -> Self {
        Self {
            to: Principal::session(to),
            surface,
            reply,
            wake: true,
            immediate,
            meant_for: None,
            why: String::new(),
        }
    }
}

impl From<Delivery> for EntryDelivery {
    fn from(d: Delivery) -> Self {
        let immediate = d.is_immediate();
        Self {
            to: d.to,
            surface: d.surface,
            reply: d.reply,
            wake: d.wake,
            immediate,
            meant_for: d.meant_for,
            why: d.why,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartSessionReq {
    pub room_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub done_when: String,
    #[serde(default)]
    pub brief: String,
    #[serde(flatten)]
    pub behavior: SessionBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_budget: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartSessionRes {
    pub session: SessionRecord,
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseSessionReq {
    pub room_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseSessionRes {
    pub closed: Vec<SessionId>,
    pub dropped_deliveries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostRes {
    pub event_id: String,
    pub seq: u64,
    pub delivered_to: Vec<SessionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetPausedReq {
    pub room_id: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadFeedReq {
    pub room_id: String,
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub const MAX_FEED_TAIL_LIMIT: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadFeedTailReq {
    pub room_id: String,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub feed_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadFeedTailRes {
    pub head_seq: u64,
    pub entries: Vec<FeedEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardRef {
    pub seq: u64,
    pub event_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct OwnerPostReq {
    pub room_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reply_to: String,
    #[serde(default)]
    pub forward: Option<ForwardRef>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Serialize, Deserialize)]
pub struct OwnerDmReq {
    pub room_id: String,
    pub session_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Serialize, Deserialize)]
pub struct OwnerPendingReq {
    pub room_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSummary {
    pub id: String,
    pub name: String,
    pub paused: bool,
    pub feed_head: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListRoomsRes {
    pub rooms: Vec<RoomSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDeferred {
    pub provider_id: String,
    #[serde(default)]
    pub provider_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session: SessionRecord,
    pub depth: usize,
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<SessionDeferred>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListSessionsRes {
    pub room_id: String,
    pub sessions: Vec<SessionSummary>,
}
