use std::sync::Arc;

use dyna_github_core::git_http::{is_protected_branch, takes_name as branch_takes_name};
use dyna_github_core::valid_repo;
use dyna_session_contracts::{ListNodesReq, ListNodesRes, METHOD_LIST_NODES, SESSION_TREE};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, OPS_SERVICE, SERVICE};
use crate::ops::Principal;
use crate::ops_open::{KIND_PR_OPEN, PrOpenReq, PrOpenRes};
use crate::store::load_repos;

pub(crate) struct SessionName {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
}

#[derive(Deserialize)]
struct Submitted {
    operation: SubmittedOp,
}

#[derive(Deserialize)]
pub(crate) struct SubmittedOp {
    #[serde(default)]
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub decider: Option<Value>,
    #[serde(default)]
    pub result: Option<SubmittedResult>,
}

#[derive(Deserialize)]
pub(crate) struct SubmittedResult {
    pub ok: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub cause: String,
    #[serde(default)]
    pub output: Value,
}

pub(crate) async fn submit_op(host: &dyn Host, payload: Value) -> Result<SubmittedOp, HostError> {
    let submitted: Submitted = decode(host.call(OPS_SERVICE, "op_submit", payload).await?)?;
    Ok(submitted.operation)
}

pub(crate) fn failure(result: SubmittedResult) -> HostError {
    HostError::new(
        if result.cause.is_empty() {
            "failed"
        } else {
            &result.cause
        },
        result.summary,
    )
}

fn resolve_actor(principal: &Principal, req: &PrOpenReq) -> Result<(String, String), HostError> {
    match principal {
        Principal::Session {
            session_id,
            room_id,
        } => Ok((session_id.clone(), room_id.clone())),
        Principal::Owner => {
            if req.session_id.is_empty() || req.room_id.is_empty() {
                return Err(HostError::new(
                    "invalid",
                    "session_id and room_id are required",
                ));
            }
            Ok((req.session_id.clone(), req.room_id.clone()))
        }
    }
}

fn validate_fields(req: &PrOpenReq) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new(
            "invalid",
            "the session has no repository; specify repo",
        ));
    }
    if req.title.trim().is_empty() {
        return Err(HostError::new("invalid", "title is required"));
    }
    if req.base.trim().is_empty() {
        return Err(HostError::new("invalid", "base is required, such as main"));
    }
    Ok(())
}

pub(crate) async fn room_sessions(
    host: &dyn Host,
    room_id: &str,
) -> Result<Vec<SessionName>, HostError> {
    let listed: ListNodesRes = call_json(
        host,
        SESSION_TREE,
        METHOD_LIST_NODES,
        &ListNodesReq {
            scope_id: Some(room_id.to_owned()),
            ..ListNodesReq::default()
        },
    )
    .await?;
    Ok(listed
        .nodes
        .into_iter()
        .map(|node| SessionName {
            id: node.session_id,
            name: node.name.unwrap_or_default(),
            parent: node.parent_id,
        })
        .collect())
}

pub(crate) fn takes_name(head: &str, name: &str) -> bool {
    !is_protected_branch(head, None) && branch_takes_name(head, name)
}

pub(crate) struct CheckedOpen {
    pub repo: String,
    pub head: String,
    pub defaulted: bool,
}

pub(crate) async fn check_open(
    host: &dyn Host,
    req: &PrOpenReq,
    ids: (&str, &str),
) -> Result<CheckedOpen, HostError> {
    let (session_id, room_id) = ids;
    let repos = load_repos(host).await?;
    let registered = repos
        .values()
        .find(|r| r.room_id == room_id && r.repo.eq_ignore_ascii_case(&req.repo))
        .ok_or_else(|| {
            HostError::new(
                "forbidden",
                format!("repository {} is not in the room", req.repo),
            )
        })?;
    let sessions = room_sessions(host, room_id).await?;
    let name = sessions
        .iter()
        .find(|s| s.id == session_id)
        .map(|s| s.name.clone())
        .ok_or_else(|| {
            HostError::new(
                "session_not_found",
                format!("session '{session_id}' is not in room '{room_id}'"),
            )
        })?;
    let defaulted = req.head.is_empty();
    let head = if defaulted {
        name.clone()
    } else {
        req.head.clone()
    };
    if !takes_name(&head, &name) {
        return Err(HostError::new(
            "forbidden",
            format!(
                "branch {head} is not allowed for session {name}; push to {name}, or to a name that starts with {name}-, and open the PR from that"
            ),
        ));
    }
    if let Some(other) = sessions
        .iter()
        .find(|s| s.id != session_id && s.name.len() > name.len() && takes_name(&head, &s.name))
    {
        return Err(HostError::new(
            "forbidden",
            format!("branch {head} belongs to session {}", other.name),
        ));
    }
    Ok(CheckedOpen {
        repo: registered.repo.clone(),
        head,
        defaulted,
    })
}

pub(crate) async fn pr_open(
    host: Arc<dyn Host>,
    principal: &Principal,
    mut req: PrOpenReq,
) -> Result<PrOpenRes, HostError> {
    let (session_id, room_id) = resolve_actor(principal, &req)?;
    validate_fields(&req)?;
    let checked = check_open(host.as_ref(), &req, (&session_id, &room_id)).await?;
    req.repo = checked.repo;
    req.head = checked.head;
    req.head_defaulted = checked.defaulted;
    req.session_id = session_id.clone();
    req.room_id = room_id.clone();
    let submit = json!({
        "kind": KIND_PR_OPEN,
        "class": "auto",
        "room_id": room_id,
        "actor_session": session_id,
        "plugin_id": ID,
        "execute_service": SERVICE,
        "summary": format!("open a PR in {}: {}", req.repo, req.title),
        "card": {
            "title": format!("Open a PR in {}", req.repo),
            "body": req.title,
            "details": { "base": req.base, "head": req.head, "draft": req.draft },
        },
        "args": encode(&req)?,
    });
    let op = submit_op(host.as_ref(), submit).await?;
    match op.result {
        Some(result) if op.state == "done" && result.ok => decode(result.output),
        Some(result) => Err(failure(result)),
        None => Err(HostError::new(
            "not_executed",
            format!("the PR was not opened; the operation is {}", op.state),
        )),
    }
}
