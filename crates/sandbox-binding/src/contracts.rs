use serde::{Deserialize, Serialize};

pub const METHOD_SANDBOX_ENSURE: &str = "sandbox_ensure";
pub const METHOD_SANDBOX_LIST_TOOLS: &str = "sandbox_list_tools";
pub const METHOD_SANDBOX_INVOKE_TOOL: &str = "sandbox_invoke_tool";
pub const METHOD_SANDBOX_CAPACITY: &str = "sandbox_capacity";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetThreadSandboxReq {
    pub session_id: String,
    pub runtime_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetThreadSandboxReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSandboxRes {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEnsureReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEnsureRes {
    pub session_id: String,
    pub runtime_id: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxListToolsReq {
    pub session_id: String,
}

pub type SandboxListToolsRes = nacho_contracts::tools::ListToolsRes;
pub type SandboxInvokeToolReq = nacho_contracts::tools::InvokeToolReq;
pub type SandboxInvokeToolRes = nacho_contracts::tools::InvokeToolRes;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SandboxCapacityRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub healthy: bool,
}
