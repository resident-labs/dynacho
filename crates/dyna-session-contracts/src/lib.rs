#![forbid(unsafe_code)]

use nacho_contracts::llm::ToolDef;
use serde::{Deserialize, Serialize};

mod acp;
pub mod ops;
mod profiles;
pub use acp::*;
pub use profiles::*;

pub const SESSION_INBOX: &str = "service.session_inbox";
pub const SESSION_TREE: &str = "service.session_tree";
pub const TOPIC_JOB_WAIT: &str = "dyna.jobs.wait";
pub const TOPIC_CODEMODE_ADMISSION: &str = "dyna.tools.codemode_admission";
pub const TOPIC_TOOL_DECLARATIONS: &str = "dyna.tools.declarations";
pub const TOPIC_BOXED_TOOL_CALL: &str = "dyna.tools.boxed_call";
pub const TOPIC_BOXED_TOOL_EXCLUSIONS: &str = "dyna.jobs.boxed_tool_exclusions";
pub const TOPIC_BOXED_REQUEST_STATUS: &str = "dyna.tools.boxed_request_status";
pub const TOPIC_COMPUTE_READY: &str = "dyna.compute.ready";
pub const TOPIC_PROMPT_UPDATED: &str = "dyna.prompt.updated";
pub const EVENT_BOXED_SUBCALL: &str = "boxed_subcall";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxedSubcallOutcome {
    Ok,
    Error,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxedSubcallRecord {
    pub run_id: String,
    pub subcall_id: String,
    pub tool: String,
    pub outcome: BoxedSubcallOutcome,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeReady {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub generation: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptUpdated {
    pub session_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BoxedRequestStatus {
    pub session_id: String,
    pub id: String,
    pub outcome: Option<RequestOutcome>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RequestOutcome {
    Pending,
    Approved { tool_name: String, message: String },
    Allowed { result: serde_json::Value },
    Failed { result: serde_json::Value },
    Denied { reason: String },
    Withdrawn,
    Expired,
    Answered { answer: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CodemodeAdmission {
    pub session_id: String,
    pub direct_tool: Option<String>,
}

impl CodemodeAdmission {
    pub fn validated_tool(&self, session_id: &str) -> Option<String> {
        if self.session_id != session_id {
            return None;
        }
        self.direct_tool
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolDeclarations {
    pub session_id: String,
    pub tools: Vec<ToolDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boxed_tool: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BoxedToolCall {
    pub session_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxedToolExclusionsQuery {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BoxedToolExclusionsStatus {
    Bound { policy_exclusions: Vec<String> },
    Denied { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxedToolExclusions {
    pub session_id: String,
    #[serde(flatten)]
    pub status: BoxedToolExclusionsStatus,
}

pub const METHOD_DELIVER: &str = "deliver";
pub const METHOD_INTERRUPT_PENDING: &str = "interrupt_pending";
pub const METHOD_LINK_DELIVER: &str = "link_deliver";
pub const METHOD_LINK_INTERRUPT: &str = "link_interrupt";
pub const METHOD_GET_NODE: &str = "get_node";
pub const METHOD_LIST_NODES: &str = "list_nodes";
pub const METHOD_SESSION_RUNTIME_KIND: &str = "session_runtime_kind";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRuntimeKind {
    Native,
    Acp,
    Unmanaged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntimeKindReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntimeKindRes {
    pub kind: SessionRuntimeKind,
}
pub const UNBOUNDED_TURN_MAX_STEPS: u32 = u32::MAX;

pub use nacho_contracts::file_store::AttachmentRef;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobCompletionStatus {
    #[default]
    Finished,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCompletion {
    pub id: String,
    #[serde(default)]
    pub status: JobCompletionStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobWaitTransition {
    Background,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobWait {
    pub session_id: String,
    pub id: String,
    pub label: String,
    pub transition: JobWaitTransition,
    #[serde(default)]
    pub waiting: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverReq {
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    pub text: String,
    pub kind: String,
    pub wake: bool,
    #[serde(default)]
    pub immediate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_completion: Option<JobCompletion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverRes {
    pub delivered: bool,
    pub woke: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptPendingReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptPendingRes {
    pub pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetNodeReq {
    pub session_id: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNodesReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default)]
    pub include_inactive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeNode {
    pub session_id: String,
    pub scope_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub ancestors: Vec<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default)]
    pub has_children: bool,
    #[serde(default = "default_true")]
    pub active: bool,
}

impl Default for SessionTreeNode {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            scope_id: String::new(),
            name: None,
            scope_name: None,
            profile: None,
            parent_id: None,
            ancestors: Vec::new(),
            children: Vec::new(),
            has_children: false,
            active: true,
        }
    }
}

pub const TOPIC_PENDING_BACKGROUND_JOBS: &str = "dyna.jobs.pending_background";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingBackgroundJobs {
    pub session_id: String,
    pub count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNodesRes {
    pub nodes: Vec<SessionTreeNode>,
}
