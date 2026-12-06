use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode};
use crate::mcp::{
    PendingMcp, SessionMcpAuth, cli_tool_defs, discover_extra_mcp_tools, tool_is_excluded,
};
use crate::turn::AgentCliState;
use crate::vendor::AcpVendor;

pub(crate) const TOPIC_AGENT_CLI_MCP_SERVERS: &str = "agent_cli.mcp_servers";

pub(crate) async fn prepare<'a, H: Host + ?Sized>(
    state: &'a AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    (session_id, direct_tool): (&'a str, Option<&str>),
    bearer: String,
) -> Result<(Vec<Value>, PendingMcp<'a>), HostError> {
    let url = state
        .mcp_addr
        .map(|addr| format!("http://{addr}/mcp/{session_id}/sandbox"));
    let local = url.as_ref().map(|url| {
        json!({
            "name": "sandbox",
            "type": "http",
            "url": url,
            "headers": [{ "name": "Authorization", "value": format!("Bearer {bearer}") }],
        })
    });
    let payload = json!({ "session_id": session_id, "servers": local.as_slice() });
    let (mut servers, policy_exclusions, discovered_extra_mcp_tools) = if let Some(tool) = direct_tool
    {
        let local = local.as_ref().ok_or_else(bridge_unavailable)?;
        let excluded = narrow_exclusions(host, (session_id, tool), payload, local).await?;
        (vec![local.clone()], excluded, Vec::new())
    } else {
        ordinary_servers(host, payload).await?
    };
    let only_local = local
        .as_ref()
        .is_some_and(|local| servers.as_slice() == std::slice::from_ref(local));
    let auth = SessionMcpAuth {
        bearer: Some(bearer),
        vendor: Arc::clone(vendor),
        in_flight: Arc::default(),
        policy_exclusions,
        discovered_extra_mcp_tools,
        direct_tool: direct_tool.map(str::to_owned),
        owner: None,
        telemetry: only_local.then(Arc::default),
        mcp_tool_images_supported: Arc::default(),
    };
    let pending = state.mcp_registry.begin_launch(session_id, auth)?;
    tracing::debug!(
        target: "dyna_acp_cli",
        session_id,
        direct_tool = ?direct_tool,
        local_descriptor = only_local || local.as_ref().is_some_and(|local| servers.contains(local)),
        "prepared CLI launch"
    );
    if let (Some(url), Some(local)) = (url.as_deref(), local.as_ref())
        && let Some(url) = vendor.local_mcp_launch_url(url, direct_tool.is_some())
    {
        let url = Value::from(url);
        for server in &mut servers {
            if server == local {
                server["url"] = url.clone();
            }
        }
    }
    Ok((servers, pending))
}

async fn narrow_exclusions<H: Host + ?Sized>(
    host: &H,
    (session_id, tool): (&str, &str),
    payload: Value,
    local: &Value,
) -> Result<Vec<String>, HostError> {
    let resolved: McpServersReply = decode(host.emit(TOPIC_AGENT_CLI_MCP_SERVERS, payload).await?)?;
    if !resolved
        .servers
        .iter()
        .filter(|server| {
            server["name"]
                .as_str()
                .is_some_and(|name| name.trim() == "sandbox")
        })
        .eq(std::iter::once(local))
    {
        return Err(bridge_unavailable());
    }
    let excluded = trim_exclusions(resolved.exclude_sandbox_tools);
    if tool_is_excluded(tool, &excluded) {
        return Err(HostError::new(
            "tool_excluded",
            "The admitted CLI tool is excluded by the session's tool policy.",
        ));
    }
    cli_tool_defs(host, session_id, &excluded, Some(tool)).await?;
    Ok(excluded)
}

#[derive(Deserialize)]
struct McpServersReply {
    servers: Vec<Value>,
    #[serde(default)]
    exclude_sandbox_tools: Vec<String>,
}

fn trim_exclusions(raw: Vec<String>) -> Vec<String> {
    raw.into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn bridge_unavailable() -> HostError {
    HostError::new(
        "cli_tool_bridge_unavailable",
        "The local CLI tool bridge cannot honor this turn's tool selection.",
    )
}

async fn ordinary_servers<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<(Vec<Value>, Vec<String>, Vec<String>), HostError> {
    let resolved: McpServersReply = decode(host.emit(TOPIC_AGENT_CLI_MCP_SERVERS, payload).await?)?;
    let policy_exclusions = trim_exclusions(resolved.exclude_sandbox_tools);
    let discovered_extra_mcp_tools = discover_extra_mcp_tools(&resolved.servers).await;
    Ok((
        resolved.servers,
        policy_exclusions,
        discovered_extra_mcp_tools,
    ))
}
