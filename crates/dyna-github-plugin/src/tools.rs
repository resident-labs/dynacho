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
const GITHUB_ACTIONS: [&str; 1] = ["api"];
const FORWARDED_ARGS: [&str; 11] = [
    "repo", "number", "title", "body", "base", "head", "draft", "all", "method", "path", "query",
];

const PR_DESCRIPTION: &str = "Open and track pull requests. open creates a PR from your branch and tracks it for you, so you are woken on CI, review and merge changes; it returns the number and url. head must be your session name or start with your session name and a dash, and the repository must be one of your room's; head defaults to your session name. title, base and body are what GitHub shows; set draft to open a draft. track follows a PR you did not open with pr open, such as one on an upstream repository; its base or head repository must be in your room. untrack stops tracking one. status shows one tracked PR as of the last poll. list shows the room's tracked open PRs with their review, CI and merge state; set all to add merged and closed ones. Omit repo only when your session has a repository. Merging is not a tool: the root session or the owner merges.";

const ISSUE_DESCRIPTION: &str = "Track GitHub issues so you are woken on their changes. track follows an issue by repo and number; untrack stops; status shows one tracked issue as of the last poll; list shows the room's tracked open issues, and all adds closed ones. Omit repo only when your session has a repository.";

const GITHUB_DESCRIPTION: &str = "Call GitHub's REST API as the owner's account. action api takes method (GET, POST, PUT, PATCH or DELETE), path, query (an object) and body (an object). The path starts with / and names an api.github.com endpoint such as /repos/<owner>/<repo>/issues; it has no host, query string or fragment (use query), no empty, . or .. segments, and no percent escapes except inside contents/<path>. Reads of your room's repositories and of public repositories run at once; the answer is wrapped as outside text, cut at 100 KB, and next holds the URL of the next page, which you ask for yourself. /search, /user, /gists, /notifications and /graphql are for the room's root only. Writes only reach repositories registered to your room, and are grouped by what they do: comment, review-changes, approve, edit, close, merge, contents, branch, delete, release, actions, projects, other. A write runs at once when you have authority for its kind (the room's root always); otherwise it waits for the first session above you with authority, and you are woken when it is decided. A write naming an issue or PR you do not own has its own .foreign kind. To open a PR use the pr tool with action open, not this one. GitHub refuses to approve a PR by its own author, and every PR sessions open is authored by the owner's account, so approve works only on PRs written by someone else. Files are pushed with PUT /repos/<owner>/<repo>/contents/<path>.";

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

fn github_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": GITHUB_ACTIONS },
            "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"] },
            "path": { "type": "string", "description": "api.github.com path starting with /, such as /repos/owner/name/pulls/7" },
            "query": { "type": "object", "description": "query string parameters, such as per_page" },
            "body": { "type": "object", "description": "JSON request body for writes" }
        },
        "required": ["action", "method", "path"]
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
        ToolDef {
            name: "github".to_owned(),
            description: GITHUB_DESCRIPTION.to_owned(),
            parameters: github_parameters(),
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
        "github" => &GITHUB_ACTIONS,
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
