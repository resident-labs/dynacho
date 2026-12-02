use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, decode, encode};
use crate::models::{LinkEnvelope, TokenRecord};

pub(crate) async fn handle_mcp_rpc<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
    body: Value,
) -> Value {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "dyna-link", "version": "0.1.0" },
        })),
        "notifications/initialized" => Ok(json!({})),
        "tools/list" => list_tools(host, token).await,
        "tools/call" => call_tool(host, token, params).await,
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown MCP method {method}"),
        )),
    };
    match result {
        Ok(val) => json!({ "jsonrpc": "2.0", "id": id, "result": val }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32000, "message": err.message },
        }),
    }
}

async fn list_tools<H: Host + ?Sized>(host: &H, token: &TokenRecord) -> Result<Value, HostError> {
    let groups = api::link_tools(host, token).await?;
    let mut tools = Vec::new();
    for group in groups {
        for def in group.defs {
            tools.push(mcp_tool_json(def));
        }
    }
    Ok(json!({ "tools": tools }))
}

async fn call_tool<H: Host + ?Sized>(
    host: &H,
    token: &TokenRecord,
    params: Value,
) -> Result<Value, HostError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let groups = api::link_tools(host, token).await?;
    let service = groups
        .into_iter()
        .find_map(|g| g.defs.iter().any(|d| d.name == name).then_some(g.service))
        .ok_or_else(|| HostError::new("unknown_tool", format!("unknown link tool '{name}'")))?;
    let mut args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if let Some(obj) = args.as_object_mut() {
        obj.remove("toolSummary");
    }
    let envelope = LinkEnvelope {
        session_id: token.session_id.clone(),
        room_id: token.room_id.clone(),
        payload: json!({ "tool_name": name, "arguments": args }),
    };
    let raw = host.call(&service, "link_tool", encode(&envelope)?).await?;
    let invoked: InvokeToolRes = decode(raw)?;
    Ok(mcp_tool_result(&invoked))
}

fn mcp_tool_json(def: ToolDef) -> Value {
    json!({
        "name": def.name,
        "description": def.description,
        "inputSchema": def.parameters,
    })
}

fn mcp_tool_result(res: &InvokeToolRes) -> Value {
    let text = if res.output.is_empty() {
        res.summary.clone()
    } else {
        res.output.clone()
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": !res.ok,
    })
}
