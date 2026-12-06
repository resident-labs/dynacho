use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::handle_link_op;
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::models::LinkEnvelope;

const TOOL_NAME: &str = "op";
const ACTIONS: [&str; 9] = [
    "ask",
    "decide",
    "answer",
    "withdraw",
    "list",
    "get",
    "grant",
    "revoke",
    "authority",
];

const DESCRIPTION: &str = "Answer and manage requests that climb the session tree. A gated action you may not run yourself becomes a request to the first session above you with authority over its kind; that session allows it, denies it, or forwards it up, and the room's root forwards to the owner. decide answers a request waiting on you: id, decision (allow, deny or forward), an optional reason, and optional grant (with allow, also grants the requester authority for this kind until its session closes); allow runs it. ask puts a question to your parent (text, meanwhile: what you do while waiting, optional blocked and client_id); it climbs the tree, only what root forwards reaches the owner. The result says who it waits on. Each session above may answer a question with answer (id and text) or pass it up with decide and decision forward. withdraw cancels a request or question you made. list shows the requests and questions waiting on you, with all to include finished requests; get shows one by id. grant gives a session strictly under you authority over kinds (dot-separated patterns such as github.edit.*, where a trailing * covers every deeper kind), only patterns you hold yourself; revoke takes grants back. authority shows what a session may run without asking (default: you).";

#[derive(Deserialize)]
struct LinkToolPayload {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: TOOL_NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ACTIONS },
                "id": { "type": "string", "description": "operation or question id (op_… or q_…), for decide, answer, withdraw and get" },
                "decision": { "type": "string", "enum": ["allow", "deny", "forward"], "description": "decide: your answer" },
                "reason": { "type": "string", "description": "decide and withdraw: why" },
                "grant": { "type": "boolean", "description": "decide with allow: also grant the requester authority for this kind until its session closes" },
                "text": { "type": "string", "description": "ask: the question; answer: your answer to it" },
                "meanwhile": { "type": "string", "description": "ask: what you do while waiting" },
                "blocked": { "type": "boolean", "description": "ask: you cannot continue until it is answered" },
                "client_id": { "type": "string", "description": "ask: a retry with the same client_id returns the same question" },
                "session": { "type": "string", "description": "grant, revoke and authority: the session id" },
                "kinds": { "type": "array", "items": { "type": "string" }, "description": "grant and revoke: kind patterns" },
                "all": { "type": "boolean", "description": "list: include finished requests" }
            },
            "required": ["action"]
        }),
    }]
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def,
        };
        if let Ok(input) = encode(&req) {
            let _ = host.call(services::TOOLS, "register_tool", input).await;
        }
    }
}

pub(crate) async fn unregister_tools<H: Host + ?Sized>(host: &H) {
    for plugin_id in [ID, "nacho.github"] {
        let _ = host
            .call(
                services::TOOLS,
                "unregister_plugin",
                json!({ "plugin_id": plugin_id }),
            )
            .await;
    }
}

fn tool_result(ok: bool, summary: String, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

async fn run_op_tool<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    env: LinkEnvelope,
    tool_name: &str,
) -> Result<Value, HostError> {
    if tool_name != TOOL_NAME {
        return Err(HostError::new(
            "unknown_tool",
            format!("unsupported tool '{tool_name}'"),
        ));
    }
    let action = env
        .payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let result = match handle_link_op(host, gate, env).await {
        Ok(value) => tool_result(true, format!("op {action} ok"), value.to_string()),
        Err(err) => tool_result(false, format!("error [{}]", err.code), err.message),
    };
    encode(&result)
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "invoke_tool" => invoke_tool(host, gate, input).await,
        "link_tool" => link_tool(host, gate, decode(input)?).await,
        _ => encode(&tool_defs()),
    }
}

async fn invoke_tool<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    input: Value,
) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input)?;
    if req.session_id.trim().is_empty() {
        return Err(HostError::new(
            "session_not_found",
            format!("session '{}' is not registered in any room", req.session_id),
        ));
    }
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: req.session_id.clone(),
        },
    )
    .await
    .map_err(|err| {
        if err.code == "session_not_found" {
            HostError::new(
                "session_not_found",
                format!("session '{}' is not registered in any room", req.session_id),
            )
        } else {
            err
        }
    })?;
    if node.scope_id.is_empty() {
        return Err(HostError::new(
            "session_not_found",
            format!("session '{}' is not registered in any room", req.session_id),
        ));
    }
    let env = LinkEnvelope {
        session_id: req.session_id,
        room_id: node.scope_id,
        payload: req.arguments,
    };
    run_op_tool(host, gate, env, &req.tool_name).await
}

pub(crate) async fn link_tool<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let call: LinkToolPayload = decode(env.payload)?;
    let env = LinkEnvelope {
        session_id: env.session_id,
        room_id: env.room_id,
        payload: call.arguments,
    };
    run_op_tool(host, gate, env, &call.tool_name).await
}
