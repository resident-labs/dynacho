use std::io::{self, Write};

use dyna_room::repo::split_repo;
use dyna_room::types::Principal;
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, PreInvokePayload};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::api::{commit_op_submit, finish_submit};
use crate::authority::{RoomView, load_room_view};
use crate::domain::{canonical_json_sha256, truncate_label};
use crate::host::{Gate, Host, call_json, decode, encode};
use crate::manifest::ID;
use crate::models::{DEFAULT_EXPIRES_IN_MS, OpClass, OpResult, OpState, OpSubmitReq, Operation};
use crate::store::{
    cleanup_github_op_payload, delete_github_op_payload, get_github_op_payload,
    put_github_op_payload,
};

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
const MAX_GITHUB_OP_PAYLOAD_BYTES: usize = 18 * 1024 * 1024;
const MAX_BRANCH_LEN: usize = 256;
const MAX_PATH_LEN: usize = 1024;
const PAYLOAD_ID_HEX_LEN: usize = 24;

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
    pub payload_sha256: String,
    #[serde(default)]
    pub expires_at_ms: i64,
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

struct StagedPayload {
    payload_id: String,
    payload_sha256: String,
    stored: StoredGithubOpPayload,
}

enum ToolRoute {
    RepoRead,
    RepoWrite,
    CreateRepo,
}

struct BoundedCounter {
    count: usize,
    limit: usize,
}

impl Write for BoundedCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.count = self.count.saturating_add(buf.len());
        if self.count > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "payload exceeds size limit",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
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
    let (room_id, view) = match resolve_open_caller(host, &payload.session_id).await {
        Ok(resolved) => resolved,
        Err(reason) => return halt_denied(payload, reason),
    };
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
    let kind = format!(
        "github.{}.{}",
        payload.tool_name,
        encode_repo_kind_segment(&repo)
    );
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

async fn resolve_open_caller<H: Host + ?Sized>(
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
    let Some(snap) = view.snap.as_ref() else {
        return Err("room session tree is unavailable".to_owned());
    };
    if !snap.is_open(session_id) {
        return Err(format!("session '{session_id}' is not an open room member"));
    }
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

fn validate_payload_bounds(arguments: &Value) -> Result<(), String> {
    let mut counter = BoundedCounter {
        count: 0,
        limit: MAX_GITHUB_OP_PAYLOAD_BYTES,
    };
    serde_json::to_writer(&mut counter, arguments)
        .map_err(|_| format!("github payload exceeds {MAX_GITHUB_OP_PAYLOAD_BYTES} byte limit"))?;
    for key in ["branch", "head", "base"] {
        if let Some(val) = arguments.get(key).and_then(Value::as_str)
            && val.len() > MAX_BRANCH_LEN
        {
            return Err(format!("{key} exceeds {MAX_BRANCH_LEN} bytes"));
        }
    }
    if let Some(path) = arguments.get("path").and_then(Value::as_str)
        && path.len() > MAX_PATH_LEN
    {
        return Err(format!("path exceeds {MAX_PATH_LEN} bytes"));
    }
    Ok(())
}

fn compute_payload_sha256(
    session_id: &str,
    room_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> String {
    canonical_json_sha256(&json!({
        "session_id": session_id,
        "room_id": room_id,
        "tool_name": tool_name,
        "arguments": arguments,
    }))
}

fn build_staged_payload(
    payload: &PreInvokePayload,
    room_id: &str,
    now_ms: i64,
) -> StagedPayload {
    let payload_sha256 = compute_payload_sha256(
        &payload.session_id,
        room_id,
        &payload.tool_name,
        &payload.arguments,
    );
    let payload_id = payload_sha256[..PAYLOAD_ID_HEX_LEN].to_owned();
    let stored = StoredGithubOpPayload {
        session_id: payload.session_id.clone(),
        room_id: room_id.to_owned(),
        tool_name: payload.tool_name.clone(),
        arguments: payload.arguments.clone(),
        payload_sha256: payload_sha256.clone(),
        expires_at_ms: now_ms.saturating_add(DEFAULT_EXPIRES_IN_MS),
    };
    StagedPayload {
        payload_id,
        payload_sha256,
        stored,
    }
}

async fn submit_pending_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
    target: OpTarget<'_>,
) -> GateOutcome {
    if let Err(reason) = validate_payload_bounds(&payload.arguments) {
        return halt_denied(payload, reason);
    }
    let staged = build_staged_payload(&payload, target.room_id, host.now_ms());
    if let Err(err) = put_github_op_payload(host, &staged.payload_id, &staged.stored).await {
        return halt_denied(
            payload,
            format!("failed to stage github payload: {}", err.message),
        );
    }
    let req = build_op_submit_req(&payload, &target, &staged);
    let (operation, deduplicated, immediate) = match commit_op_submit(host, gate, req).await {
        Ok(committed) => committed,
        Err(err) => {
            log_delete_payload(host, &staged.payload_id).await;
            return halt_denied(payload, err.message);
        }
    };
    let final_op = if deduplicated {
        operation
    } else {
        match finish_submit(host, gate, operation, immediate).await {
            Ok(res) => res.operation,
            Err(err) => {
                log_delete_payload(host, &staged.payload_id).await;
                return halt_denied(payload, err.message);
            }
        }
    };
    outcome_from_submitted_op(host, payload, final_op).await
}

async fn log_delete_payload<H: Host + ?Sized>(host: &H, payload_id: &str) {
    if let Err(err) = delete_github_op_payload(host, payload_id).await {
        host.log(
            "warn",
            &format!("failed to delete github payload '{payload_id}': {}", err.message),
        );
    }
}

fn build_op_submit_req(
    payload: &PreInvokePayload,
    target: &OpTarget<'_>,
    staged: &StagedPayload,
) -> OpSubmitReq {
    let summary = build_op_summary(&payload.tool_name, target.repo, &payload.arguments);
    let args = compact_op_args(&payload.tool_name, target.repo, &payload.arguments, staged);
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
            cleanup_github_op_payload(host, &op).await;
            halt_denied(
                payload,
                format!("operation '{}' ended in {:?}", op.id, op.state),
            )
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
    let (payload_id, expected_sha, expected_tool) = match read_binding_fields(running) {
        Ok(fields) => fields,
        Err(reason) => return failed_op("invalid_payload", &reason),
    };
    let loaded = get_github_op_payload::<_, StoredGithubOpPayload>(host, payload_id).await;
    log_delete_payload(host, payload_id).await;
    let stored = match loaded {
        Ok(Some(stored)) => stored,
        Ok(None) => return failed_op("not_found", "missing stored github operation payload"),
        Err(err) => return failed_op(&err.code, &err.message),
    };
    if let Err((cause, reason)) =
        verify_execution_binding(host, running, &stored, expected_sha, expected_tool).await
    {
        return failed_op(cause, &reason);
    }
    invoke_stored_github_tool(host, stored).await
}

fn read_binding_fields(running: &Operation) -> Result<(&str, &str, &str), String> {
    let payload_id = running
        .args
        .get("payload_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing github payload_id".to_owned())?;
    let expected_sha = running
        .args
        .get("payload_sha256")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing github payload_sha256".to_owned())?;
    let expected_tool = running
        .args
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing github tool_name".to_owned())?;
    Ok((payload_id, expected_sha, expected_tool))
}

async fn verify_execution_binding<H: Host + ?Sized>(
    host: &H,
    running: &Operation,
    stored: &StoredGithubOpPayload,
    expected_sha: &str,
    expected_tool: &str,
) -> Result<(), (&'static str, String)> {
    if stored.room_id != running.room_id
        || running.actor.session_id() != Some(stored.session_id.as_str())
        || stored.tool_name != expected_tool
    {
        return Err((
            "forbidden",
            "stored github payload does not match operation scope".to_owned(),
        ));
    }
    let actual_sha = compute_payload_sha256(
        &stored.session_id,
        &stored.room_id,
        &stored.tool_name,
        &stored.arguments,
    );
    if actual_sha != expected_sha || stored.payload_sha256 != expected_sha {
        return Err((
            "payload_mismatch",
            "stored github payload digest does not match approved operation".to_owned(),
        ));
    }
    let (resolved_room, _) = resolve_open_caller(host, &stored.session_id)
        .await
        .map_err(|reason| ("session_closed", reason))?;
    if resolved_room != running.room_id {
        return Err((
            "forbidden",
            "caller session no longer belongs to the operation room".to_owned(),
        ));
    }
    revalidate_stored_target(host, stored)
        .await
        .map_err(|reason| ("repo_not_in_room", reason))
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

fn extract_repo_target(arguments: &Value) -> Result<String, String> {
    let owner = arguments
        .get("owner")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid or missing repository owner".to_owned())?;
    let repo = arguments
        .get("repo")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid or missing repository name".to_owned())?;
    let full = format!("{owner}/{repo}");
    match split_repo(&full) {
        Some((o, r)) => Ok(format!("{o}/{r}")),
        None => Err("invalid repository owner/name".to_owned()),
    }
}

fn extract_create_repo_name(arguments: &Value) -> Result<String, String> {
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid or missing repository name".to_owned())?;
    if split_repo(&format!("owner/{name}")).is_some() {
        Ok(name.to_owned())
    } else {
        Err("invalid repository name".to_owned())
    }
}

pub(crate) fn encode_repo_kind_segment(repo: &str) -> String {
    let lower = repo.to_ascii_lowercase();
    let mut out = String::with_capacity(lower.len());
    for ch in lower.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '.' => out.push_str("%2E"),
            other => out.push(other),
        }
    }
    out
}

fn build_op_summary(tool_name: &str, repo: Option<&str>, arguments: &Value) -> String {
    let target = repo.unwrap_or("github");
    match tool_name {
        CREATE_REPO_TOOL => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            format!("{tool_name} {name}")
        }
        "github_commit_files" => {
            let branch = arguments.get("branch").and_then(Value::as_str).unwrap_or("");
            let files = arguments
                .get("files")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let deleted = arguments
                .get("deleted_paths")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            format!("{tool_name} on {target} ({branch}, {files} file(s), {deleted} deleted)")
        }
        "github_create_pr" => {
            let head = arguments.get("head").and_then(Value::as_str).unwrap_or("");
            let base = arguments
                .get("base")
                .and_then(Value::as_str)
                .unwrap_or("main");
            let title = arguments
                .get("title")
                .and_then(Value::as_str)
                .map(|t| truncate_label(t, TITLE_LIMIT))
                .unwrap_or_default();
            format!("{tool_name} on {target} ({head} -> {base}: {title})")
        }
        "github_merge_pr" | "github_comment_issue" => {
            let num = arguments.get("number").and_then(Value::as_u64).unwrap_or(0);
            format!("{tool_name} on {target} #{num}")
        }
        "github_put_file" => {
            let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
            format!("{tool_name} on {target} ({path})")
        }
        "github_create_branch" => {
            let branch = arguments.get("branch").and_then(Value::as_str).unwrap_or("");
            format!("{tool_name} on {target} ({branch})")
        }
        "github_create_issue" => {
            let title = arguments
                .get("title")
                .and_then(Value::as_str)
                .map(|t| truncate_label(t, TITLE_LIMIT))
                .unwrap_or_default();
            format!("{tool_name} on {target}: {title}")
        }
        _ => format!("{tool_name} on {target}"),
    }
}

fn compact_op_args(
    tool_name: &str,
    repo: Option<&str>,
    arguments: &Value,
    staged: &StagedPayload,
) -> Value {
    let mut map = Map::new();
    map.insert("tool_name".to_owned(), Value::String(tool_name.to_owned()));
    map.insert(
        "payload_id".to_owned(),
        Value::String(staged.payload_id.clone()),
    );
    map.insert(
        "payload_sha256".to_owned(),
        Value::String(staged.payload_sha256.clone()),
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
