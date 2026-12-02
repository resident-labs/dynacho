use serde::{Deserialize, Serialize};

pub const SANDBOX_ROUTER_SERVICE: &str = "service.sandbox_router";
pub const METHOD_SANDBOX_ENSURE: &str = "sandbox_ensure";
pub const METHOD_SANDBOX_LIST_TOOLS: &str = "sandbox_list_tools";
pub const METHOD_SANDBOX_INVOKE_TOOL: &str = "sandbox_invoke_tool";
pub const METHOD_SANDBOX_CAPACITY: &str = "sandbox_capacity";
pub const TOPIC_AGENT_CLI_MCP_SERVERS: &str = "agent_cli.mcp_servers";
pub const ERR_NEEDS_VM: &str = "needs_vm";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxTier {
    Isolate,
    #[default]
    Vm,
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
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxListToolsReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SandboxCapacityRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub healthy: bool,
}

#[cfg(test)]
mod tests;
