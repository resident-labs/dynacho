use dyna_room::types::Principal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_EXPIRES_IN_MS: i64 = 24 * 60 * 60 * 1000;
pub const QUESTION_TEXT_LIMIT: usize = 4000;
pub const QUESTION_ANSWERED_LIST_LIMIT: usize = 20;
pub const CLIENT_ID_LIMIT: usize = 64;
pub const HOLD_LABEL_LIMIT: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpClass {
    Auto,
    #[default]
    Owner,
    Delegated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainEntry {
    pub session: String,
    pub action: Decision,
    pub at_ms: i64,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpState {
    Pending,
    Approved,
    Running,
    Done,
    Failed,
    Denied,
    Withdrawn,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionState {
    Pending,
    Answered,
    Withdrawn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpCard {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cause: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub output: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Once,
    Grant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    #[serde(default)]
    pub room_id: String,
    pub kind: String,
    #[serde(default)]
    pub class: OpClass,
    pub state: OpState,
    pub actor: Principal,
    pub requested_by: String,
    #[serde(default)]
    pub args: Value,
    pub args_sha256: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub execute_service: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<OpCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decider: Option<Principal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<Principal>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<OpResult>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<ChainEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct OpBucket {
    #[serde(default)]
    pub next_num: u64,
    #[serde(default)]
    pub ops: Vec<Operation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OpIndexEntry {
    pub room_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRecord {
    pub id: String,
    pub room_id: String,
    pub session_id: String,
    pub text: String,
    pub meanwhile: String,
    #[serde(default)]
    pub blocked: bool,
    pub state: QuestionState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub answer: String,
    pub asked_at_ms: i64,
    #[serde(default)]
    pub answered_at_ms: i64,
    #[serde(default)]
    pub withdrawn_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<ChainEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<Principal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RoomQuestions {
    #[serde(default)]
    pub next_num: u64,
    #[serde(default)]
    pub questions: Vec<QuestionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QuestionIndexEntry {
    pub room_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEntry {
    pub pattern: String,
    pub granter: Principal,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct AuthorityRecord {
    #[serde(default)]
    pub entries: Vec<GrantEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpSubmitReq {
    pub kind: String,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub actor: Option<Principal>,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub execute_service: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub class: Option<OpClass>,
    #[serde(default)]
    pub expires_in_ms: Option<i64>,
    #[serde(default)]
    pub card: Option<OpCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpSubmitRes {
    pub operation: Operation,
    #[serde(default)]
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpDecideReq {
    pub id: String,
    pub decision: Decision,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub grant: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpDecideRes {
    pub operation: Operation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpWithdrawReq {
    pub id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpWithdrawRes {
    pub operation: Operation,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpListReq {
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpListRes {
    pub operations: Vec<Operation>,
    #[serde(default)]
    pub questions: Vec<QuestionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpGetReq {
    pub id: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpGetRes {
    pub operation: Operation,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpExpireReq {
    #[serde(default)]
    pub now_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpExpireRes {
    pub expired: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecuteApprovedReq {
    pub op_id: String,
    pub kind: String,
    pub room_id: String,
    pub actor: Principal,
    pub args: Value,
    pub requested_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionAskReq {
    pub room_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    pub text: String,
    pub meanwhile: String,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionAskRes {
    pub question: QuestionRecord,
    #[serde(default)]
    pub waiting_on: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionAnswerReq {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionAnswerRes {
    pub question: QuestionRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionForwardReq {
    pub id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionListReq {
    pub room_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionListRes {
    pub questions: Vec<QuestionRecord>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TransferredHold {
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TransferredEvent {
    #[allow(dead_code)]
    pub from_session_id: String,
    pub to_session_id: String,
    #[serde(default)]
    pub holds: Vec<TransferredHold>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionClosedEvent {
    pub room_id: String,
    #[serde(default)]
    pub closed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifyRefuse {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifyGateSpec {
    pub kind: String,
    #[serde(default)]
    pub class: OpClass,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<OpCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassifyDecision {
    Refuse(ClassifyRefuse),
    Gate(ClassifyGateSpec),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifyPayload {
    pub room_id: String,
    pub session_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub decision: Option<ClassifyDecision>,
}
