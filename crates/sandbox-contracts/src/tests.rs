use serde_json::json;

use crate::{
    ERR_NEEDS_VM, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SANDBOX_ROUTER_SERVICE, SandboxCapacityRes, SandboxEnsureReq,
    SandboxEnsureRes, SandboxListToolsReq, SandboxTier, TOPIC_AGENT_CLI_MCP_SERVERS,
};

#[test]
fn reexports_match_nacho_contracts_runtime() {
    assert_eq!(
        METHOD_SANDBOX_ENSURE,
        nacho_contracts::runtime::METHOD_SANDBOX_ENSURE
    );
    assert_eq!(
        METHOD_SANDBOX_LIST_TOOLS,
        nacho_contracts::runtime::METHOD_SANDBOX_LIST_TOOLS
    );
    assert_eq!(
        METHOD_SANDBOX_INVOKE_TOOL,
        nacho_contracts::runtime::METHOD_SANDBOX_INVOKE_TOOL
    );
    assert_eq!(
        METHOD_SANDBOX_CAPACITY,
        nacho_contracts::runtime::METHOD_SANDBOX_CAPACITY
    );
    let _: fn(SandboxEnsureReq) -> nacho_contracts::runtime::SandboxEnsureReq = |x| x;
    let _: fn(SandboxEnsureRes) -> nacho_contracts::runtime::SandboxEnsureRes = |x| x;
    let _: fn(SandboxListToolsReq) -> nacho_contracts::runtime::SandboxListToolsReq = |x| x;
    let _: fn(SandboxCapacityRes) -> nacho_contracts::runtime::SandboxCapacityRes = |x| x;
}

#[test]
fn dynacho_sandbox_constants_and_tier_roundtrip() {
    assert_eq!(SANDBOX_ROUTER_SERVICE, "service.sandbox_router");
    assert_eq!(TOPIC_AGENT_CLI_MCP_SERVERS, "agent_cli.mcp_servers");
    assert_eq!(ERR_NEEDS_VM, "needs_vm");
    assert_eq!(SandboxTier::default(), SandboxTier::Vm);
    assert_eq!(
        serde_json::to_value(SandboxTier::Isolate).unwrap(),
        json!("isolate")
    );
    assert_eq!(
        serde_json::from_value::<SandboxTier>(json!("vm")).unwrap(),
        SandboxTier::Vm
    );
}
