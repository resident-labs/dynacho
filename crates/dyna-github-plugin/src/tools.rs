use std::sync::Arc;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::dispatch_method;
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::ops::{PluginState, Principal};

const PR_ACTIONS: [&str; 5] = ["open", "track", "untrack", "status", "list"];
const ISSUE_ACTIONS: [&str; 4] = ["track", "untrack", "status", "list"];
const FORWARDED_ARGS: [&str; 8] = [
    "repo", "number", "title", "body", "base", "head", "draft", "all",
];

const PR_DESCRIPTION: &str = "Open and track pull requests. open creates a PR from your branch and tracks it for you, so you are woken on CI, review and merge changes; it returns the number and url. head must be your session name or start with your session name and a dash, and the repository must be one of your room's; head defaults to your session name. title, base and body are what GitHub shows; set draft to open a draft. track follows a PR you did not open with pr open, such as one on an upstream repository; its base or head repository must be in your room. untrack stops tracking one. status shows one tracked PR as of the last poll. list shows the room's tracked open PRs with their review, CI and merge state; set all to add merged and closed ones. Omit repo only when your session has a repository. Merging is not a tool: the root session or the owner merges.";

const ISSUE_DESCRIPTION: &str = "Track GitHub issues so you are woken on their changes. track follows an issue by repo and number; untrack stops; status shows one tracked issue as of the last poll; list shows the room's tracked open issues, and all adds closed ones. Omit repo only when your session has a repository.";

#[derive(Deserialize)]
struct SessionRoom {
    room_id: Option<String>,
}

#[derive(Deserialize)]
struct ToolArguments {
    #[serde(default)]
    action: String,
}

#[derive(Deserialize)]
struct LinkToolPayload {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

fn pr_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": PR_ACTIONS },
            "repo": { "type": "string", "description": "owner/name" },
            "number": { "type": "integer", "description": "PR number, for track, untrack and status" },
            "title": { "type": "string", "description": "open: the PR title" },
            "body": { "type": "string", "description": "open: the PR description" },
            "base": { "type": "string", "description": "open: the branch to merge into, such as main" },
            "head": { "type": "string", "description": "open: your branch; your session name, or a name starting with it and a dash" },
            "draft": { "type": "boolean", "description": "open: open as a draft" },
            "all": { "type": "boolean", "description": "list: include merged and closed PRs" }
        },
        "required": ["action"]
    })
}

fn issue_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ISSUE_ACTIONS },
            "repo": { "type": "string", "description": "owner/name" },
            "number": { "type": "integer", "description": "issue number, for track, untrack and status" },
            "all": { "type": "boolean", "description": "list: include closed issues" }
        },
        "required": ["action"]
    })
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "pr".to_owned(),
            description: PR_DESCRIPTION.to_owned(),
            parameters: pr_parameters(),
        },
        ToolDef {
            name: "issue".to_owned(),
            description: ISSUE_DESCRIPTION.to_owned(),
            parameters: issue_parameters(),
        },
    ]
}

pub(crate) async fn register_tools<H: Host + ?Sized>(host: &H) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def,
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
}

pub(crate) async fn unregister_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

fn ok_tool(summary: &str, output: String) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: summary.to_owned(),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

fn err_tool(code: &str, message: &str) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: format!("error [{code}]"),
        output: message.to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

fn method_for(tool_name: &str, action: &str) -> Result<String, HostError> {
    let actions: &[&str] = match tool_name {
        "pr" => &PR_ACTIONS,
        "issue" => &ISSUE_ACTIONS,
        other => {
            return Err(HostError::new(
                "unknown_tool",
                format!("unsupported tool '{other}'"),
            ));
        }
    };
    if !actions.contains(&action) {
        return Err(HostError::new(
            "invalid_args",
            format!("{tool_name} has no action '{action}'"),
        ));
    }
    Ok(format!("{tool_name}_{action}"))
}

fn forwarded(arguments: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = arguments.as_object() {
        for key in FORWARDED_ARGS {
            if let Some(value) = map.get(key) {
                out.insert(key.to_owned(), value.clone());
            }
        }
    }
    Value::Object(out)
}

async fn run_tool(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    call: (&str, Value),
) -> Result<InvokeToolRes, HostError> {
    let (tool_name, arguments) = call;
    let args: ToolArguments = decode(arguments.clone())?;
    let method = method_for(tool_name, &args.action)?;
    match dispatch_method(state, host, principal, &method, forwarded(&arguments)).await {
        Ok(value) => Ok(ok_tool(&format!("{method} ok"), value.to_string())),
        Err(err) => Ok(err_tool(&err.code, &err.message)),
    }
}

pub(crate) async fn invoke_tool(
    state: &PluginState,
    host: Arc<dyn Host>,
    input: Value,
) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input)?;
    let found: SessionRoom = call_json(
        host.as_ref(),
        ROOMS_SERVICE,
        "get_session_room",
        &json!({ "session_id": req.session_id }),
    )
    .await?;
    let room_id = found.room_id.ok_or_else(|| {
        HostError::new(
            "session_not_found",
            format!("session '{}' is not registered in any room", req.session_id),
        )
    })?;
    let principal = Principal::Session {
        session_id: req.session_id,
        room_id,
    };
    encode(&run_tool(state, host, &principal, (&req.tool_name, req.arguments)).await?)
}

pub(crate) async fn link_tool(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    payload: Value,
) -> Result<Value, HostError> {
    let req: LinkToolPayload = decode(payload)?;
    encode(&run_tool(state, host, principal, (&req.tool_name, req.arguments)).await?)
}
