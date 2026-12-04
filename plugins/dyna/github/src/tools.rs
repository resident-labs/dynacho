use std::sync::Arc;

use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::dispatch_method;
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{ID, SERVICE};
use crate::ops::{PluginState, Principal};

const PR_ACTIONS: [&str; 14] = [
    "open", "track", "untrack", "status", "list", "read", "comment", "review", "edit", "merge",
    "close", "reopen", "ready", "draft",
];
const ISSUE_ACTIONS: [&str; 10] = [
    "track", "untrack", "status", "list", "open", "read", "comment", "edit", "close", "reopen",
];
const GITHUB_ACTIONS: [&str; 1] = ["api"];
const FORWARDED_ARGS: [&str; 18] = [
    "repo",
    "number",
    "title",
    "body",
    "base",
    "head",
    "draft",
    "all",
    "include_body",
    "method",
    "path",
    "query",
    "event",
    "labels",
    "assignees",
    "commit_title",
    "commit_message",
    "reason",
];

const PR_DESCRIPTION: &str = "Open and track pull requests. open creates a PR from your branch and tracks it for you, so you are woken on CI, review and merge changes; it returns the number and url. head must be your session name or start with your session name and a dash, and the repository must be one of your room's; head defaults to your session name. title, base and body are what GitHub shows; set draft to open a draft. track follows a PR you did not open with pr open, such as one on an upstream repository; its base or head repository must be in your room. untrack stops tracking one. status shows one tracked PR as of the last poll. list shows the room's tracked open PRs with their review, CI and merge state; set all to add merged and closed ones. Omit repo only when your session has a repository; for read, comment, review, edit, merge, close and reopen, omitting it uses the room's repository when the room has exactly one. read shows a compact summary of any PR of a repository you can read (metadata, branches, SHAs, mergeability and labels, without the description; set include_body to read a bounded description; status has CI and reviews for tracked ones), wrapped as outside text. comment adds a comment (body). review takes event comment, approve or request_changes and a body (required for comment and request_changes); sessions act as the owner's GitHub account and GitHub refuses to approve a PR by its own author (422 \"Can not approve your own pull request\"), so approve only works on PRs written by someone else; do not retry it. edit changes title, body, labels or assignees. ready marks a draft PR ready for review and draft converts it back to a draft; both need authority for github.edit like edit, and return unchanged when the PR is already in that state. merge takes method merge, squash or rebase and commit_title and commit_message; it runs at once only when you have authority for github.merge (the room's root always), otherwise it waits for the first session above you with authority. close and reopen change the state. Every write runs at once when you have authority for its kind, otherwise it waits and you are woken when it is decided; a write on a PR you do not own is a .foreign kind. list and status cover tracked PRs of the room; read covers any readable one.";

const ISSUE_DESCRIPTION: &str = "Track GitHub issues so you are woken on their changes. track follows an issue by repo and number; untrack stops; status shows one tracked issue as of the last poll; list shows the room's tracked open issues, and all adds closed ones. Omit repo only when your session has a repository; for open, read, comment, edit, close and reopen, omitting it uses the room's repository when the room has exactly one. open creates an issue (title, body, labels, assignees). read shows any issue you can read as outside text. comment, edit (title, body, labels, assignees), close (reason completed or not_planned) and reopen change one; they run at once when you have authority for the kind (the room's root always), otherwise they wait for the first session above you with authority. list and status cover tracked issues; read covers any readable one.";

const GITHUB_DESCRIPTION: &str = "Call GitHub's REST API as the owner's account. action api takes method (GET, POST, PUT, PATCH or DELETE), path, query (an object) and body (an object). The path starts with / and names an api.github.com endpoint such as /repos/<owner>/<repo>/issues; it has no host, query string or fragment (use query), no empty, . or .. segments, and no percent escapes except inside contents/<path>. Reads of your room's repositories and of public repositories run at once; the answer is wrapped as outside text, cut at 100 KB, and next holds the URL of the next page if GitHub supplies one. For GET /repos/<owner>/<repo>/actions/jobs/<id>/logs, use query.offset (a UTF-8 byte offset, initially 0) and pass back next_offset until absent, or use query.tail=true for the last 100 KB directly. These log options are applied locally, not sent to GitHub. /search, /user, /gists, /notifications and /graphql are for the room's root only. Writes only reach repositories registered to your room, and are grouped by what they do: comment, review-changes, approve, edit, close, merge, contents, branch, delete, release, actions, projects, other. A write runs at once when you have authority for its kind (the room's root always); otherwise it waits for the first session above you with authority, and you are woken when it is decided. A write naming an issue or PR you do not own has its own .foreign kind. To open a PR use the pr tool with action open, not this one. GitHub refuses to approve a PR by its own author, and every PR sessions open is authored by the owner's account, so approve works only on PRs written by someone else. Files are pushed with PUT /repos/<owner>/<repo>/contents/<path>.";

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
            "number": { "type": "integer", "description": "PR number, for every action but open and list" },
            "event": { "type": "string", "enum": ["comment", "approve", "request_changes"], "description": "review: what the review does" },
            "method": { "type": "string", "enum": ["merge", "squash", "rebase"], "description": "merge: how to merge" },
            "commit_title": { "type": "string", "description": "merge: the merge commit title" },
            "commit_message": { "type": "string", "description": "merge: the merge commit message" },
            "labels": { "type": "array", "items": { "type": "string" }, "description": "edit: replaces the labels" },
            "assignees": { "type": "array", "items": { "type": "string" }, "description": "edit: replaces the assignees" },
            "title": { "type": "string", "description": "open and edit: the PR title" },
            "body": { "type": "string", "description": "open, edit, comment and review: the text" },
            "base": { "type": "string", "description": "open: the branch to merge into, such as main" },
            "head": { "type": "string", "description": "open: your branch; your session name, or a name starting with it and a dash" },
            "draft": { "type": "boolean", "description": "open: open as a draft" },
            "all": { "type": "boolean", "description": "list: include merged and closed PRs" },
            "include_body": { "type": "boolean", "description": "read: include a bounded PR description" }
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
            "number": { "type": "integer", "description": "issue number, for every action but open and list" },
            "title": { "type": "string", "description": "open and edit: the issue title" },
            "body": { "type": "string", "description": "open, edit and comment: the text" },
            "labels": { "type": "array", "items": { "type": "string" }, "description": "open and edit: the labels" },
            "assignees": { "type": "array", "items": { "type": "string" }, "description": "open and edit: the assignees" },
            "reason": { "type": "string", "enum": ["completed", "not_planned"], "description": "close: why" },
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
    let node: SessionTreeNode = call_json(
        host.as_ref(),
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
    let principal = Principal::Session {
        session_id: req.session_id,
        room_id: node.scope_id,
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
