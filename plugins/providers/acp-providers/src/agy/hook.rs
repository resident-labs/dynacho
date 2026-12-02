use serde_json::{Value, json};

const DENY_REASON: &str = "Built-in local tools are disabled; use the sandbox and configured MCP tools.";

pub fn evaluate_hook_input(raw: &str) -> Value {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return deny();
    };
    if is_allowed_hook_call(&parsed) {
        json!({ "decision": "allow" })
    } else {
        deny()
    }
}

fn deny() -> Value {
    json!({ "decision": "deny", "reason": DENY_REASON })
}

fn is_allowed_hook_call(payload: &Value) -> bool {
    let tool = payload.get("toolCall").unwrap_or(payload);
    let Some(name) = tool.get("name").and_then(Value::as_str) else {
        return false;
    };
    if name.starts_with("mcp_sandbox_") || name.starts_with("mcp_dyna_") {
        return true;
    }
    if name != "call_mcp_tool" {
        return false;
    }
    let args = tool
        .get("args")
        .or_else(|| tool.get("rawInput"))
        .unwrap_or(&Value::Null);
    let server = args
        .get("ServerName")
        .or_else(|| args.get("serverName"))
        .and_then(Value::as_str);
    matches!(server, Some("sandbox" | "dyna"))
}
