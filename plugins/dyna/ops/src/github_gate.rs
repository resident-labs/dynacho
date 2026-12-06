use dyna_room::types::Principal;
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolRes, PreInvokePayload};
use serde_json::{Value, json};

use crate::api::handle_op_submit;
use crate::authority::{RoomView, load_room_view, valid_pattern};
use crate::host::{Gate, Host, HostError, call_json};
use crate::manifest::ID;
use crate::models::{OpClass, OpSubmitReq};

const GITHUB_TOOL_PREFIX: &str = "github_";
const READ_ONLY_GITHUB_TOOLS: [&str; 6] = [
    "github_whoami",
    "github_get_file",
    "github_list_prs",
    "github_read_pr",
    "github_list_issues",
    "github_read_issue",
];
const EXECUTE_METHOD_INVOKE_TOOL: &str = "invoke_tool";
const APPROVAL_SUMMARY: &str = "approval required";

#[derive(Debug, Clone)]
pub(crate) enum GateOutcome {
    Pass(PreInvokePayload),
    Halt(PreInvokePayload),
}

struct OpTarget<'a> {
    room_id: &'a str,
    repo: Option<&'a str>,
    kind: &'a str,
}

pub(crate) async fn on_pre_invoke<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
) -> GateOutcome {
    if !payload.tool_name.starts_with(GITHUB_TOOL_PREFIX)
        || READ_ONLY_GITHUB_TOOLS.contains(&payload.tool_name.as_str())
    {
        return GateOutcome::Pass(payload);
    }
    let (room_id, view) = match resolve_caller_room(host, &payload.session_id).await {
        Ok(resolved) => resolved,
        Err(reason) => return halt_with(payload, reason),
    };
    let Some(snap) = view.snap.as_ref() else {
        return halt_with(
            payload,
            "github write denied: room session tree is unavailable".to_owned(),
        );
    };
    if !snap.is_open(&payload.session_id) {
        let sid = payload.session_id.clone();
        return halt_with(
            payload,
            format!("github write denied: session '{sid}' is not an open room member"),
        );
    }
    if snap.is_root(&payload.session_id) {
        return GateOutcome::Pass(payload);
    }
    let target_repo = extract_target_repo(&payload.tool_name, &payload.arguments);
    let kind = build_kind(&payload.tool_name, target_repo.as_deref());
    if view.holds(&payload.session_id, &kind) {
        return GateOutcome::Pass(payload);
    }
    let target = OpTarget {
        room_id: &room_id,
        repo: target_repo.as_deref(),
        kind: &kind,
    };
    submit_pending_op(host, gate, payload, target).await
}

async fn resolve_caller_room<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(String, RoomView), String> {
    if session_id.trim().is_empty() {
        return Err("github write denied: caller session is missing".to_owned());
    }
    let room_id = resolve_room_id(host, session_id)
        .await
        .map_err(|err| format!("github write denied: {}", err.message))?;
    let view = load_room_view(host, &room_id)
        .await
        .map_err(|err| format!("github write denied: {}", err.message))?;
    Ok((room_id, view))
}

async fn resolve_room_id<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<String, HostError> {
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if node.scope_id.trim().is_empty() {
        return Err(HostError::new(
            "session_not_found",
            format!("session '{session_id}' is not registered in any room"),
        ));
    }
    Ok(node.scope_id)
}

async fn submit_pending_op<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    payload: PreInvokePayload,
    target: OpTarget<'_>,
) -> GateOutcome {
    let summary = match target.repo {
        Some(repo) => format!("{} on {repo}", payload.tool_name),
        None => payload.tool_name.clone(),
    };
    let req = OpSubmitReq {
        kind: target.kind.to_owned(),
        room_id: target.room_id.to_owned(),
        actor: Some(Principal::session(&payload.session_id)),
        actor_session: None,
        plugin_id: Some(ID.to_owned()),
        args: json!({
            "session_id": &payload.session_id,
            "tool_name": &payload.tool_name,
            "arguments": &payload.arguments,
        }),
        summary,
        execute_service: services::GITHUB.to_owned(),
        execute_method: EXECUTE_METHOD_INVOKE_TOOL.to_owned(),
        client_id: None,
        class: Some(OpClass::Delegated),
        expires_in_ms: None,
        card: None,
    };
    match handle_op_submit(host, gate, req).await {
        Ok(res) => halt_with(
            payload,
            format!("pending approval: op {} ({})", res.operation.id, target.kind),
        ),
        Err(err) => halt_with(payload, format!("github write denied: {}", err.message)),
    }
}

fn halt_with(mut payload: PreInvokePayload, output: String) -> GateOutcome {
    payload.result = Some(InvokeToolRes {
        ok: false,
        summary: APPROVAL_SUMMARY.to_owned(),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    });
    GateOutcome::Halt(payload)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_target_repo(tool_name: &str, arguments: &Value) -> Option<String> {
    let owner = non_empty_str(arguments.get("owner"));
    let repo_field = if tool_name == "github_create_repo" {
        non_empty_str(arguments.get("name"))
    } else {
        non_empty_str(arguments.get("repo"))
    };
    let candidate = match (owner, repo_field) {
        (Some(owner), Some(repo)) => format!("{owner}/{repo}"),
        (None, Some(repo)) if tool_name == "github_create_repo" => repo.to_owned(),
        _ => return None,
    };
    if candidate.contains('*')
        || candidate.chars().any(char::is_whitespace)
        || !valid_pattern(&candidate)
    {
        return None;
    }
    Some(candidate)
}

fn build_kind(tool_name: &str, target_repo: Option<&str>) -> String {
    match target_repo {
        Some(repo) => format!("github.{tool_name}.{repo}"),
        None => format!("github.{tool_name}"),
    }
}
