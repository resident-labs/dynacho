use serde::{Deserialize, Serialize};

pub type RoomId = String;
pub type RoomName = String;
pub type SessionId = String;
pub type EventId = String;
pub type TurnId = String;
pub type GoalId = String;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Principal {
    Owner,
    Engine,
    Service { name: String },
    Session { session: SessionId },
}

impl Principal {
    pub fn session(id: impl Into<SessionId>) -> Self {
        Self::Session { session: id.into() }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session { session } => Some(session.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Feed,
    Dm,
    Card,
    Session,
    Engine,
    Service,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Conversation {
    #[default]
    Feed,
    Dm { session: SessionId },
    Discord { channel: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyKind {
    #[default]
    None,
    Final,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplyChannel {
    pub kind: ReplyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Principal>,
    #[serde(default)]
    pub home: Conversation,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reply_to: EventId,
}

impl ReplyChannel {
    pub fn none() -> Self {
        Self {
            kind: ReplyKind::None,
            target: None,
            home: Conversation::Feed,
            reply_to: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    #[default]
    Pending,
    Taken,
    Read,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnQueue {
    Steer,
    FollowUp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub seq: u64,
    pub to: Principal,
    pub surface: Surface,
    pub reply: ReplyChannel,
    pub wake: bool,
    #[serde(default)]
    pub state: DeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<TurnQueue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meant_for: Option<SessionId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalReply {
    pub reply: ReplyChannel,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub posted: EventId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostCreated {
    pub text: String,
    #[serde(default)]
    pub home: Conversation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Principal>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default)]
    pub spoken: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<CrossRoomSource>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hook: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossRoomSource {
    pub room: RoomId,
    #[serde(default)]
    pub room_name: RoomName,
    #[serde(default)]
    pub session_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostEvent {
    pub id: EventId,
    pub seq: u64,
    pub from: Principal,
    pub post: PostCreated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Open,
    Closing,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxState {
    #[default]
    Ready,
    Pending,
    Creating,
    Starting,
    Stopped,
    Failed,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxWant {
    #[default]
    None,
    Close,
    Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingReason {
    Capacity,
    RoomHost,
    RoomLimit,
    InvalidSize,
    PoolFailed,
    Other,
}

impl PendingReason {
    pub fn is_lasting(self) -> bool {
        matches!(
            self,
            Self::RoomHost | Self::RoomLimit | Self::InvalidSize | Self::PoolFailed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnCause {
    #[default]
    None,
    Closed,
    NotStarted,
    OutputLimit,
    WorkflowFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    Owner,
    Jobs,
    Children,
    Workflow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWaiting {
    pub kind: WaitKind,
    pub count: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl SessionWaiting {
    pub fn label(&self) -> String {
        match self.kind {
            WaitKind::Owner => {
                if self.count == 1 {
                    "an answer from the owner".to_owned()
                } else {
                    format!("{} answers from the owner", self.count)
                }
            }
            WaitKind::Jobs => {
                if self.count == 1 {
                    "a background job".to_owned()
                } else {
                    format!("{} background jobs", self.count)
                }
            }
            WaitKind::Children => {
                if self.count == 1 && !self.name.is_empty() {
                    self.name.clone()
                } else if self.count == 1 {
                    "a child session".to_owned()
                } else {
                    format!("{} child sessions", self.count)
                }
            }
            WaitKind::Workflow => {
                if !self.name.is_empty() && self.count <= 1 {
                    format!("workflow {}", self.name)
                } else {
                    format!("{} workflows", self.count)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsibilityKind {
    Turn,
    ShellJob,
    Terminal,
    Workflow,
    Goal,
    Pr,
    Issue,
    Question,
    Child,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Responsibility {
    pub kind: ResponsibilityKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckinState {
    Idle,
    Blocked,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Box,
    Turn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub kind: HoldKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    ShellJob,
    OwnerQuestion,
    OwnerOp,
    Workflow,
    Terminal,
}
