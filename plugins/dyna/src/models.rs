pub(crate) use dyna_room::api::{
    EntryDelivery, FeedEntry, RoomTree, SessionBehavior, SessionRecord,
};
use dyna_room::settle::NoticeKind;
use dyna_room::types::{
    AttachmentRef, Conversation, Delivery, PostCreated, Principal, ReplyChannel, RoomId, SessionId,
    Surface,
};
use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use nacho_contracts::llm::ImageAttachment;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomsConfig {
    #[serde(default)]
    pub remote_runtime: Option<String>,
    #[serde(default)]
    pub owner_utc_offset_minutes: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoomRepo {
    pub repo: String,
    #[serde(default)]
    pub pr_events: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoomMeta {
    pub id: RoomId,
    pub name: String,
    pub root_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<RoomRepo>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub created_at_ms: i64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement: Option<crate::turn_settlement::PendingSettlement>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionRuntime {
    #[serde(default)]
    pub watermark: u64,
    #[serde(default, skip_serializing_if = "crate::attachment_delivery::DeliveryFiles::is_empty")]
    pub delivery_files: crate::attachment_delivery::DeliveryFiles,
    #[serde(default)]
    pub last_log_seq: u64,
    #[serde(default)]
    pub open_deliveries: Vec<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<ActiveTurn>,
    #[serde(default)]
    pub replies_owed: Vec<ReplyChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_dm_notice_seq: Option<u64>,
    #[serde(default)]
    pub last_activity_ms: i64,
    #[serde(default)]
    pub last_turn_ended_ms: i64,
    #[serde(default)]
    pub last_turn_ended_seq: u64,
    #[serde(default)]
    pub box_changed_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_context: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_box: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_steers: Vec<SteerItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<crate::account_switch::Continuation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_model_cache: Option<PreModelDelivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_job_releases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreModelDelivery {
    pub turn_id: u64,
    pub step: u32,
    pub append: Vec<PreModelMessage>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attachments_verified: bool,
}

impl PreModelDelivery {
    pub(crate) fn replay(&self) -> Vec<PreModelMessage> {
        let mut messages = self.append.clone();
        if !self.attachments_verified {
            for message in &mut messages {
                message.attachments.clear();
            }
        }
        messages
    }

    pub(crate) fn answers(&self, payload: &PreModelPayload) -> bool {
        self.turn_id == payload.turn_id && self.step == payload.step
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClaimedOrigin {
    pub origin: dyna_room::input_provenance::InputOrigin,
    pub surface: Surface,
    pub body_start: usize,
    pub body_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SteerItem {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ClaimedOrigin>,
}

impl SteerItem {
    pub(crate) fn plain(prompt: String) -> Self {
        Self {
            prompt,
            images: Vec::new(),
            attachments: Vec::new(),
            origin: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PostReq {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reply_to: String,
    #[serde(default)]
    pub end_turn: bool,
    #[serde(default)]
    pub forward: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

pub(crate) struct PostInput {
    pub room_id: String,
    pub from: Principal,
    pub surface: Surface,
    pub req: PostReq,
    pub attachments: Vec<AttachmentRef>,
}

pub(crate) fn post_entry(
    event_id: &str,
    input: &PostInput,
    post: (Conversation, Vec<Principal>),
    deliveries: Vec<Delivery>,
    created_at_ms: i64,
) -> FeedEntry {
    FeedEntry {
        id: event_id.to_owned(),
        seq: 0,
        from: input.from.clone(),
        surface: input.surface,
        post: PostCreated {
            text: input.req.text.clone(),
            home: post.0,
            mentions: post.1,
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: input.attachments.clone(),
        },
        created_at_ms,
        deliveries: deliveries.into_iter().map(EntryDelivery::from).collect(),
        end_turn: input.req.end_turn,
        notice_kind: None,
        host_exported_paths: false,
        attachments: input.attachments.clone(),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PostNoticeReq {
    pub room_id: String,
    #[serde(default)]
    pub target_session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub notice_kind: Option<NoticeKind>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub immediate: bool,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SteerSessionReq {
    pub room_id: String,
    pub session_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SteerSessionRes {
    pub session_id: SessionId,
    pub queued: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetSessionPausedReq {
    pub room_id: String,
    pub session_id: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SetSessionPausedRes {
    pub session_id: SessionId,
    pub paused: bool,
    pub resumed: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CreateRoomReq {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub root_name: Option<String>,
    #[serde(default)]
    pub root_profile: String,
    #[serde(default)]
    pub root_host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CreateRoomRes {
    pub room: RoomMeta,
    pub root_session: SessionRecord,
}
