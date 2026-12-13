pub use dyna_session_contracts::AttachmentRef;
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
#[serde(rename_all = "snake_case", from = "StoredDeliveryState")]
pub enum DeliveryState {
    #[default]
    Pending,
    Taken,
    Read,
    Closed,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredDeliveryState {
    Pending,
    Taken,
    Read,
    Closed,
    #[serde(rename = "sent")]
    RetiredLinkDelivery(serde::de::IgnoredAny),
}

impl From<StoredDeliveryState> for DeliveryState {
    fn from(state: StoredDeliveryState) -> Self {
        match state {
            StoredDeliveryState::Pending => Self::Pending,
            StoredDeliveryState::Taken => Self::Taken,
            StoredDeliveryState::Read => Self::Read,
            StoredDeliveryState::Closed | StoredDeliveryState::RetiredLinkDelivery(_) => Self::Closed,
        }
    }
}

impl DeliveryState {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Taken)
    }
}

pub(crate) fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryTiming {
    #[default]
    Immediate,
    Batched,
}

impl DeliveryTiming {
    pub fn from_immediate(immediate: bool) -> Self {
        if immediate {
            Self::Immediate
        } else {
            Self::Batched
        }
    }

    pub fn is_immediate(self) -> bool {
        self == Self::Immediate
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttachmentClaim(bool);

impl AttachmentClaim {
    pub fn is_unclaimed(&self) -> bool {
        !self.0
    }

    pub fn claim_once(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub seq: u64,
    pub to: Principal,
    pub surface: Surface,
    pub reply: ReplyChannel,
    pub wake: bool,
    #[serde(default)]
    pub timing: DeliveryTiming,
    #[serde(default)]
    pub state: DeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meant_for: Option<SessionId>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steered: bool,
    #[serde(default, skip_serializing_if = "AttachmentClaim::is_unclaimed")]
    pub attachment_claimed: AttachmentClaim,
}

impl Delivery {
    pub fn is_immediate(&self) -> bool {
        self.timing.is_immediate()
    }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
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
    InputRecorded,
    InputUnsent,
    OutputLimit,
    HandlerFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    Owner,
    Jobs,
    Children,
    Handler,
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
            WaitKind::Owner => "the owner".to_owned(),
            WaitKind::Jobs => {
                if self.count == 1 {
                    "1 job".to_owned()
                } else {
                    format!("{} jobs", self.count)
                }
            }
            WaitKind::Children => {
                if self.count == 1 {
                    format!("child {}", self.name)
                } else {
                    format!("{} children", self.count)
                }
            }
            WaitKind::Handler => {
                if self.count == 1 {
                    format!("handler {}", self.name)
                } else {
                    format!("{} handlers", self.count)
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsibilityKind {
    Turn,
    ShellJob,
    Terminal,
    Goal,
    Pr,
    Issue,
    Question,
    Child,
    Custom(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Responsibility {
    pub kind: ResponsibilityKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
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
    Handler,
    Terminal,
}
