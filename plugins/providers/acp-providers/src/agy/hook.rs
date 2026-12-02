use serde_json::{Value, json};

pub const ALLOWED_MCP_SERVERS_ENV: &str = "DYNA_ALLOWED_MCP_SERVERS";
const DENY_REASON: &str = "Built-in local tools are disabled; use the sandbox and configured MCP tools.";

pub fn parse_allowed_servers_env(raw: Option<&str>) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(value) = raw {
        for part in value.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !names.iter().any(|existing| existing == trimmed) {
                names.push(trimmed.to_owned());
            }
        }
    }
    if names.is_empty() {
        names.push("sandbox".to_owned());
    }
    names
}

pub fn evaluate_hook_input(raw: &str, allowed_servers: &[String]) -> Value {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return deny();
    };
    if is_allowed_hook_call(&parsed, allowed_servers) {
        json!({ "decision": "allow" })
    } else {
        deny()
    }
}

fn deny() -> Value {
    json!({ "decision": "deny", "reason": DENY_REASON })
}

fn is_allowed_hook_call(payload: &Value, allowed_servers: &[String]) -> bool {
    let tool = payload.get("toolCall").unwrap_or(payload);
    let Some(name) = tool.get("name").and_then(Value::as_str) else {
        return false;
    };
    if allowed_servers.iter().any(|server| {
        !server.is_empty()
            && name
                .strip_prefix("mcp_")
                .and_then(|rest| rest.strip_prefix(server.as_str()))
                .is_some_and(|rest| rest.starts_with('_'))
    }) {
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
    server.is_some_and(|s| allowed_servers.iter().any(|allowed| allowed == s))
}
