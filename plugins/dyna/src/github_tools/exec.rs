use dyna_room::types::{Principal, SessionState};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::{
    CommentIssueArgs, CreateIssueArgs, CreatePrArgs, MergePrArgs, OP_COMMENT_ISSUE,
    OP_CREATE_ISSUE, OP_CREATE_PR, OP_MERGE_PR, canonical_repo, require_room_repo,
    require_root_session, verify_pr_head_ownership,
};
use crate::host::{Host, HostError, decode};
use crate::manifest::{ID, TOPIC_GITHUB_CREATED};
use crate::ops::ExecuteApprovedReq;
use crate::store;

enum ApprovedAction {
    CreatePr(CreatePrArgs),
    CreateIssue(CreateIssueArgs),
    CommentIssue(CommentIssueArgs),
    MergePr(MergePrArgs),
}

struct CreatedEvent<'a> {
    room_id: &'a str,
    session_id: &'a str,
    repo: &'a str,
    kind: &'a str,
    item: &'a Value,
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!(
                "execute_approved requested_by '{}' is not '{ID}'",
                req.requested_by
            ),
        ));
    }
    let session_id = verify_approved_actor(host, &req.room_id, &req.actor).await?;
    let action = decode_action(&req.kind, req.args)?;
    match action {
        ApprovedAction::CreatePr(args) => {
            exec_create_pr(host, &req.room_id, session_id, args).await
        }
        ApprovedAction::CreateIssue(args) => {
            exec_create_issue(host, &req.room_id, session_id, args).await
        }
        ApprovedAction::CommentIssue(args) => exec_comment_issue(host, &req.room_id, args).await,
        ApprovedAction::MergePr(args) => exec_merge_pr(host, &req.room_id, session_id, args).await,
    }
}

fn decode_action(kind: &str, args: Value) -> Result<ApprovedAction, HostError> {
    match kind {
        OP_CREATE_PR => Ok(ApprovedAction::CreatePr(decode(args)?)),
        OP_CREATE_ISSUE => Ok(ApprovedAction::CreateIssue(decode(args)?)),
        OP_COMMENT_ISSUE => Ok(ApprovedAction::CommentIssue(decode(args)?)),
        OP_MERGE_PR => Ok(ApprovedAction::MergePr(decode(args)?)),
        other => Err(HostError::new(
            "unknown_op_kind",
            format!("unsupported github op kind '{other}'"),
        )),
    }
}

async fn exec_create_pr<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: Option<&str>,
    args: CreatePrArgs,
) -> Result<Value, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    if let Some(sid) = session_id {
        verify_pr_head_ownership(host, sid, &full, &args.head).await?;
    }
    let payload = encode_args(&args)?;
    let result = host.call(services::GITHUB, "create_pr", payload).await?;
    if let Some(sid) = session_id {
        emit_created_best_effort(
            host,
            CreatedEvent {
                room_id,
                session_id: sid,
                repo: &full,
                kind: "pr",
                item: &result,
            },
        )
        .await;
    }
    Ok(result)
}

async fn exec_create_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: Option<&str>,
    args: CreateIssueArgs,
) -> Result<Value, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    let payload = encode_args(&args)?;
    let result = host.call(services::GITHUB, "create_issue", payload).await?;
    if let Some(sid) = session_id {
        emit_created_best_effort(
            host,
            CreatedEvent {
                room_id,
                session_id: sid,
                repo: &full,
                kind: "issue",
                item: &result,
            },
        )
        .await;
    }
    Ok(result)
}

async fn exec_comment_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    args: CommentIssueArgs,
) -> Result<Value, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    host.call(services::GITHUB, "comment_issue", encode_args(&args)?)
        .await
}

async fn exec_merge_pr<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: Option<&str>,
    args: MergePrArgs,
) -> Result<Value, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    if let Some(sid) = session_id {
        require_root_session(host, room_id, sid).await?;
    }
    host.call(services::GITHUB, "merge_pr", encode_args(&args)?)
        .await
}

fn encode_args<T: serde::Serialize>(args: &T) -> Result<Value, HostError> {
    serde_json::to_value(args).map_err(|err| HostError::new("encode", err.to_string()))
}

async fn verify_approved_actor<'a, H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    actor: &'a Principal,
) -> Result<Option<&'a str>, HostError> {
    match actor {
        Principal::Owner => Ok(None),
        Principal::Session { session } => {
            let Some(room_tree) = store::get_stored_tree(host, room_id).await? else {
                return Err(HostError::new("unauthorized", "room not found"));
            };
            let Some(sess) = room_tree.sessions.get(session.as_str()) else {
                return Err(HostError::new("unauthorized", "session not found"));
            };
            if sess.state == SessionState::Closed {
                return Err(HostError::new("unauthorized", "session is closed"));
            }
            Ok(Some(session.as_str()))
        }
        _ => Err(HostError::new(
            "forbidden",
            "approved github operation requires an owner or session actor",
        )),
    }
}

async fn emit_created_best_effort<H: Host + ?Sized>(host: &H, ev: CreatedEvent<'_>) {
    let payload = json!({
        "room_id": ev.room_id,
        "session_id": ev.session_id,
        "repo": ev.repo,
        "kind": ev.kind,
        "item": ev.item,
    });
    let _ = host.emit(TOPIC_GITHUB_CREATED, payload).await;
}
