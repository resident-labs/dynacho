use dyna_room::types::Principal;
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, PreInvokePayload};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::api::{commit_op_submit, finish_submit};
use crate::authority::{RoomView, load_room_view, valid_pattern};
use crate::domain::{canonical_json_sha256, truncate_label};
use crate::host::{Gate, Host, call_json, decode, encode};
use crate::manifest::ID;
use crate::models::{OpClass, OpResult, OpState, OpSubmitReq, Operation};
use crate::store::{delete_github_op_payload, get_github_op_payload, put_github_op_payload};

const ROOMS_SERVICE: &str = "service.dyna_rooms";
const GITHUB_TOOL_PREFIX: &str = "github_";
const WHOAMI_TOOL: &str = "github_whoami";
const CREATE_REPO_TOOL: &str = "github_create_repo";
const READ_ONLY_REPO_TOOLS: [&str; 5] = [
    "github_get_file",
    "github_list_prs",
    "github_read_pr",
    "github_list_issues",
    "github_read_issue",
];
const WRITE_REPO_TOOLS: [&str; 7] = [
    "github_create_branch",
    "github_put_file",
    "github_commit_files",
    "github_create_pr",
    "github_merge_pr",
    "github_create_issue",
    "github_comment_issue",
];
const APPROVAL_SUMMARY: &str = "approval required";
const DENIED_SUMMARY: &str = "denied";
const TITLE_LIMIT: usize = 80;

#[derive(Debug, Clone)]
pub(crate) enum GateOutcome {
    Pass(PreInvokePayload),
    Halt(PreInvokePayload),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredGithubOpPayload {
    pub session_id: String,
    pub room_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

#[derive(Deserialize)]
struct RoomRepoEntry {
    repo: String,
}

#[derive(Deserialize)]
struct ListReposRes {
    #[serde(default)]
    repos: Vec<RoomRepoEntry>,
}

struct OpTarget<'a> {
    room_id: &'a str,
    repo: Option<&'a str>,
    kind: &'a str,
}

enum ToolRoute {
    RepoRead,
    RepoWrite,
    CreateRepo,
}

pub(crate) async fn on_pre_invoke<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
) -> GateOutcome {
    if !payload.tool_name.starts_with(GITHUB_TOOL_PREFIX) || payload.tool_name == WHOAMI_TOOL {
        return GateOutcome::Pass(payload);
    }
    let Some(route) = classify_tool(&payload.tool_name) else {
        let name = payload.tool_name.clone();
        return halt_denied(payload, format!("unsupported github tool '{name}'"));
    };
    let (room_id, view) = match resolve_caller_room(host, &payload.session_id).await {
        Ok(resolved) => resolved,
        Err(reason) => return halt_denied(payload, reason),
    };
    let Some(snap) = view.snap.as_ref() else {
        return halt_denied(payload, "room session tree is unavailable".to_owned());
    };
    if !snap.is_open(&payload.session_id) {
        let sid = payload.session_id.clone();
        return halt_denied(payload, format!("session '{sid}' is not an open room member"));
    }
    match route {
        ToolRoute::RepoRead => handle_repo_read(host, payload, &room_id).await,
        ToolRoute::CreateRepo => handle_create_repo(host, gate, payload, &room_id, &view).await,
        ToolRoute::RepoWrite => handle_repo_write(host, gate, payload, &room_id, &view).await,
    }
}

fn classify_tool(tool_name: &str) -> Option<ToolRoute> {
    if READ_ONLY_REPO_TOOLS.contains(&tool_name) {
        Some(ToolRoute::RepoRead)
    } else if tool_name == CREATE_REPO_TOOL {
        Some(ToolRoute::CreateRepo)
    } else if WRITE_REPO_TOOLS.contains(&tool_name) {
        Some(ToolRoute::RepoWrite)
    } else {
        None
    }
}

async fn handle_repo_read<H: Host + ?Sized>(
    host: &H,
    payload: PreInvokePayload,
    room_id: &str,
) -> GateOutcome {
    let repo = match extract_repo_target(&payload.arguments) {
        Ok(repo) => repo,
        Err(reason) => return halt_denied(payload, reason),
    };
    match verify_room_repo(host, room_id, &repo).await {
        Ok(()) => GateOutcome::Pass(payload),
        Err(reason) => halt_denied(payload, reason),
    }
}

async fn handle_create_repo<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
    room_id: &str,
    view: &RoomView,
) -> GateOutcome {
    if let Err(reason) = extract_create_repo_name(&payload.arguments) {
        return halt_denied(payload, reason);
    }
    let kind = format!("github.{CREATE_REPO_TOOL}");
    if view.is_root(&payload.session_id) || view.holds(&payload.session_id, &kind) {
        return GateOutcome::Pass(payload);
    }
    let target = OpTarget {
        room_id,
        repo: None,
        kind: &kind,
    };
    submit_pending_op(host, gate, payload, target).await
}

async fn handle_repo_write<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
    room_id: &str,
    view: &RoomView,
) -> GateOutcome {
    let repo = match extract_repo_target(&payload.arguments) {
        Ok(repo) => repo,
        Err(reason) => return halt_denied(payload, reason),
    };
    if let Err(reason) = verify_room_repo(host, room_id, &repo).await {
        return halt_denied(payload, reason);
    }
    let canonical = repo.to_ascii_lowercase();
    let kind = format!("github.{}.{canonical}", payload.tool_name);
    if view.is_root(&payload.session_id) || view.holds(&payload.session_id, &kind) {
        return GateOutcome::Pass(payload);
    }
    let target = OpTarget {
        room_id,
        repo: Some(&repo),
        kind: &kind,
    };
    submit_pending_op(host, gate, payload, target).await
}

async fn resolve_caller_room<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(String, RoomView), String> {
    if session_id.trim().is_empty() {
        return Err("caller session is missing".to_owned());
    }
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await
    .map_err(|err| err.message)?;
    if node.scope_id.trim().is_empty() {
        return Err(format!("session '{session_id}' is not registered in any room"));
    }
    let view = load_room_view(host, &node.scope_id)
        .await
        .map_err(|err| err.message)?;
    Ok((node.scope_id, view))
}

async fn verify_room_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<(), String> {
    let listed: ListReposRes = call_json(
        host,
        ROOMS_SERVICE,
        "list_repos",
        &json!({ "room_id": room_id }),
    )
    .await
    .map_err(|err| format!("unable to verify room repositories: {}", err.message))?;
    if listed
        .repos
        .iter()
        .any(|entry| entry.repo.eq_ignore_ascii_case(repo))
    {
        Ok(())
    } else {
        Err(format!(
            "repository '{repo}' is not registered in room '{room_id}'"
        ))
    }
}

async fn submit_pending_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
    target: OpTarget<'_>,
) -> GateOutcome {
    let stored = StoredGithubOpPayload {
        session_id: payload.session_id.clone(),
        room_id: target.room_id.to_owned(),
        tool_name: payload.tool_name.clone(),
        arguments: payload.arguments.clone(),
    };
    let req = build_op_submit_req(&payload, &target, &stored);
    let (operation, deduplicated, immediate) = match commit_op_submit(host, gate, req).await {
        Ok(committed) => committed,
        Err(err) => return halt_denied(payload, err.message),
    };
    if !deduplicated && let Err(err) = put_github_op_payload(host, &operation.id, &stored).await {
        return halt_denied(payload, err.message);
    }
    let final_op = if deduplicated {
        operation
    } else {
        match finish_submit(host, gate, operation, immediate).await {
            Ok(res) => res.operation,
            Err(err) => return halt_denied(payload, err.message),
        }
    };
    outcome_from_submitted_op(host, payload, final_op).await
}

fn build_op_submit_req(
    payload: &PreInvokePayload,
    target: &OpTarget<'_>,
    stored: &StoredGithubOpPayload,
) -> OpSubmitReq {
    let summary = match target.repo {
        Some(repo) => format!("{} on {repo}", payload.tool_name),
        None => payload.tool_name.clone(),
    };
    let payload_sha256 = canonical_json_sha256(&encode(stored).unwrap_or(Value::Null));
    let args = compact_op_args(&payload.tool_name, target.repo, &payload.arguments, &payload_sha256);
    OpSubmitReq {
        kind: target.kind.to_owned(),
        room_id: target.room_id.to_owned(),
        actor: Some(Principal::session(&payload.session_id)),
        actor_session: None,
        plugin_id: Some(ID.to_owned()),
        args,
        summary,
        execute_service: String::new(),
        client_id: None,
        class: Some(OpClass::Delegated),
        expires_in_ms: None,
        card: None,
    }
}

async fn outcome_from_submitted_op<H: Host + ?Sized>(
    host: &H,
    mut payload: PreInvokePayload,
    op: Operation,
) -> GateOutcome {
    match op.state {
        OpState::Pending => halt_pending(payload, &op.id),
        OpState::Done | OpState::Failed => {
            payload.result = Some(result_from_settled_op(&op));
            GateOutcome::Halt(payload)
        }
        _ => {
            delete_github_op_payload(host, &op.id).await;
            halt_denied(payload, format!("operation '{}' ended in {:?}", op.id, op.state))
        }
    }
}

fn result_from_settled_op(op: &Operation) -> InvokeToolRes {
    if let Some(op_result) = &op.result
        && let Ok(tool_res) = decode::<InvokeToolRes>(op_result.output.clone())
    {
        return tool_res;
    }
    let ok = op.state == OpState::Done;
    let summary = op
        .result
        .as_ref()
        .map(|r| r.summary.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if ok { "ok".to_owned() } else { DENIED_SUMMARY.to_owned() });
    let output = op
        .result
        .as_ref()
        .map(|r| r.output.to_string())
        .unwrap_or_else(|| summary.clone());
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

pub(crate) async fn execute_approved_github_op<H: Host + ?Sized>(
    host: &H,
    running: &Operation,
) -> (OpState, OpResult) {
    let loaded = get_github_op_payload::<_, StoredGithubOpPayload>(host, &running.id).await;
    delete_github_op_payload(host, &running.id).await;
    let stored = match loaded {
        Ok(Some(stored)) => stored,
        Ok(None) => return failed_op("not_found", "missing stored github operation payload"),
        Err(err) => return failed_op(&err.code, &err.message),
    };
    if stored.room_id != running.room_id
        || running.actor.session_id() != Some(stored.session_id.as_str())
    {
        return failed_op("forbidden", "stored github payload does not match operation scope");
    }
    if let Err(reason) = revalidate_stored_target(host, &stored).await {
        return failed_op("repo_not_in_room", &reason);
    }
    invoke_stored_github_tool(host, stored).await
}

async fn revalidate_stored_target<H: Host + ?Sized>(
    host: &H,
    stored: &StoredGithubOpPayload,
) -> Result<(), String> {
    if stored.tool_name == CREATE_REPO_TOOL {
        extract_create_repo_name(&stored.arguments).map(|_| ())
    } else if WRITE_REPO_TOOLS.contains(&stored.tool_name.as_str()) {
        let repo = extract_repo_target(&stored.arguments)?;
        verify_room_repo(host, &stored.room_id, &repo).await
    } else {
        Err(format!("unsupported github tool '{}'", stored.tool_name))
    }
}

async fn invoke_stored_github_tool<H: Host + ?Sized>(
    host: &H,
    stored: StoredGithubOpPayload,
) -> (OpState, OpResult) {
    let req = InvokeToolReq {
        session_id: stored.session_id,
        tool_name: stored.tool_name,
        arguments: stored.arguments,
    };
    match call_json::<_, _, InvokeToolRes>(host, services::GITHUB, "invoke_tool", &req).await {
        Ok(res) => settle_tool_result(res),
        Err(err) => failed_op(&err.code, &err.message),
    }
}

fn settle_tool_result(res: InvokeToolRes) -> (OpState, OpResult) {
    let output = encode(&res).unwrap_or(Value::Null);
    if res.ok {
        (
            OpState::Done,
            OpResult {
                ok: true,
                summary: res.summary,
                cause: String::new(),
                output,
            },
        )
    } else {
        let summary = if res.summary.is_empty() {
            res.output
        } else {
            res.summary
        };
        (
            OpState::Failed,
            OpResult {
                ok: false,
                summary,
                cause: "tool_failed".to_owned(),
                output,
            },
        )
    }
}

fn failed_op(cause: &str, summary: &str) -> (OpState, OpResult) {
    (
        OpState::Failed,
        OpResult {
            ok: false,
            summary: summary.to_owned(),
            cause: cause.to_owned(),
            output: Value::Null,
        },
    )
}

fn halt_pending(mut payload: PreInvokePayload, op_id: &str) -> GateOutcome {
    payload.result = Some(InvokeToolRes {
        ok: false,
        summary: APPROVAL_SUMMARY.to_owned(),
        output: json!({ "id": op_id, "state": "pending" }).to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    });
    GateOutcome::Halt(payload)
}

fn halt_denied(mut payload: PreInvokePayload, reason: String) -> GateOutcome {
    payload.result = Some(InvokeToolRes {
        ok: false,
        summary: DENIED_SUMMARY.to_owned(),
        output: json!({ "error": reason, "state": "denied" }).to_string(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    });
    GateOutcome::Halt(payload)
}

fn valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.contains("..")
        && !segment.contains('/')
        && !segment.contains('\\')
        && !segment.contains('*')
        && !segment.chars().any(char::is_whitespace)
        && valid_pattern(segment)
}

fn extract_repo_target(arguments: &Value) -> Result<String, String> {
    let owner = arguments
        .get("owner")
        .and_then(Value::as_str)
        .filter(|s| valid_repo_segment(s))
        .ok_or_else(|| "invalid or missing repository owner".to_owned())?;
    let repo = arguments
        .get("repo")
        .and_then(Value::as_str)
        .filter(|s| valid_repo_segment(s))
        .ok_or_else(|| "invalid or missing repository name".to_owned())?;
    Ok(format!("{owner}/{repo}"))
}

fn extract_create_repo_name(arguments: &Value) -> Result<String, String> {
    arguments
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| valid_repo_segment(s))
        .map(str::to_owned)
        .ok_or_else(|| "invalid or missing repository name".to_owned())
}

fn compact_op_args(
    tool_name: &str,
    repo: Option<&str>,
    arguments: &Value,
    payload_sha256: &str,
) -> Value {
    let mut map = Map::new();
    map.insert("tool_name".to_owned(), Value::String(tool_name.to_owned()));
    map.insert(
        "payload_sha256".to_owned(),
        Value::String(payload_sha256.to_owned()),
    );
    if let Some(repo) = repo {
        map.insert("repo".to_owned(), Value::String(repo.to_owned()));
    } else if let Some(name) = arguments.get("name").and_then(Value::as_str) {
        map.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    insert_compact_fields(&mut map, tool_name, arguments);
    Value::Object(map)
}

fn insert_compact_fields(map: &mut Map<String, Value>, tool_name: &str, arguments: &Value) {
    if let Some(branch) = arguments
        .get("branch")
        .or_else(|| arguments.get("head"))
        .and_then(Value::as_str)
    {
        map.insert("branch".to_owned(), Value::String(branch.to_owned()));
    }
    if let Some(path) = arguments.get("path").and_then(Value::as_str) {
        map.insert("path".to_owned(), Value::String(path.to_owned()));
    }
    if let Some(files) = arguments.get("files").and_then(Value::as_array) {
        map.insert("file_count".to_owned(), json!(files.len()));
    } else if tool_name == "github_put_file" {
        map.insert("file_count".to_owned(), json!(1));
    }
    if let Some(deleted) = arguments.get("deleted_paths").and_then(Value::as_array) {
        map.insert("deleted_count".to_owned(), json!(deleted.len()));
    }
    if let Some(number) = arguments.get("number").and_then(Value::as_u64) {
        map.insert("number".to_owned(), json!(number));
    }
    if let Some(title) = arguments.get("title").and_then(Value::as_str) {
        map.insert(
            "title".to_owned(),
            Value::String(truncate_label(title, TITLE_LIMIT)),
        );
    }
}
