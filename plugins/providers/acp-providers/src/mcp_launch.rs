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
    let mut local = url.as_ref().map(|url| {
        json!({
            "name": "sandbox",
            "type": "http",
            "url": url,
            "headers": [{ "name": "Authorization", "value": format!("Bearer {bearer}") }],
        })
    });
    let payload = json!({ "session_id": session_id, "servers": local.as_slice() });
    let (mut servers, excluded_tools) = if let Some(tool) = direct_tool {
        let local = local
            .as_ref()
            .filter(|_| state.boxed_mcp_base_url.is_some())
            .ok_or_else(bridge_unavailable)?;
        let excluded = narrow_exclusions(host, (session_id, tool), payload, local).await?;
        (vec![local.clone()], excluded)
    } else {
        ordinary_servers(host, payload).await
    };
    if let (Some(url), Some(local)) = (url, local.as_mut())
        && vendor.provider().id == crate::vibe::PROVIDER_ID
    {
        tag_vibe_catalog(local, &mut servers, &url, direct_tool.is_some());
    }
    let only_local = local
        .as_ref()
        .is_some_and(|local| servers.as_slice() == std::slice::from_ref(local));
    let auth = SessionMcpAuth {
        bearer: Some(bearer),
        vendor: Arc::clone(vendor),
        in_flight: Arc::default(),
        excluded_tools,
        direct_tool: direct_tool.map(str::to_owned),
        owner: None,
        telemetry: only_local.then(Arc::default),
    };
    let pending = state.mcp_registry.begin_launch(session_id, auth)?;
    tracing::debug!(
        target: "dyna_acp_cli",
        session_id,
        direct_tool = ?direct_tool,
        local_descriptor = only_local || local.as_ref().is_some_and(|local| servers.contains(local)),
        "prepared CLI launch"
    );
    Ok((servers, pending))
}

fn tag_vibe_catalog(local: &mut Value, servers: &mut [Value], url: &str, codemode: bool) {
    let catalog = if codemode { "codemode" } else { "ordinary" };
    let tagged_url = Value::from(format!("{url}?catalog={catalog}"));
    let mut tagged = false;
    for server in servers {
        if server == local {
            server["url"] = tagged_url.clone();
            tagged = true;
        }
    }
    if tagged {
        local["url"] = tagged_url;
    }
}

async fn narrow_exclusions<H: Host + ?Sized>(
    host: &H,
    (session_id, tool): (&str, &str),
    payload: Value,
    local: &Value,
) -> Result<Vec<String>, HostError> {
    let resolved: NarrowServers = decode(host.emit(TOPIC_AGENT_CLI_MCP_SERVERS, payload).await?)?;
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
    let excluded = resolved.exclude_sandbox_tools;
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
struct NarrowServers {
    servers: Vec<Value>,
    #[serde(default)]
    exclude_sandbox_tools: Vec<String>,
}

fn bridge_unavailable() -> HostError {
    HostError::new(
        "cli_tool_bridge_unavailable",
        "The local CLI tool bridge cannot honor this turn's tool selection.",
    )
}

async fn ordinary_servers<H: Host + ?Sized>(host: &H, payload: Value) -> (Vec<Value>, Vec<String>) {
    let resolved = host
        .emit(TOPIC_AGENT_CLI_MCP_SERVERS, payload.clone())
        .await
        .unwrap_or(payload);
    let servers = resolved
        .get("servers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut excluded: Vec<String> = resolved
        .get("exclude_sandbox_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    excluded.extend(discover_extra_mcp_tools(&servers).await);
    (servers, excluded)
}
