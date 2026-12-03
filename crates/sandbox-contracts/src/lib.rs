pub use nacho_contracts::runtime::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxEnsureRes,
    SandboxListToolsReq,
};
use serde::{Deserialize, Serialize};

pub const SANDBOX_ROUTER_SERVICE: &str = "service.sandbox_router";
pub const TOPIC_AGENT_CLI_MCP_SERVERS: &str = "agent_cli.mcp_servers";
pub const ERR_NEEDS_VM: &str = "needs_vm";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxTier {
    Isolate,
    #[default]
    Vm,
}

#[cfg(test)]
mod tests;
