mod exec;

use dyna_room::repo::split_repo;
use dyna_room::types::{Principal, SessionState};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::hydrate::{CheckoutBinding, NS_PUSH_BINDING, is_valid_git_branch, push_binding_key};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::ops;
use crate::push::require_room_repo;
use crate::push_store::{
    BranchPushState, NS_PUSH_BRANCH, approval_unavailable_error, denied_op_error, failed_op_error,
    is_allowed_push_branch, push_branch_key, validate_branch,
};
use crate::store;
use crate::tools::{err_tool, ok_tool};

pub(crate) use exec::execute_approved;

pub(crate) const OP_CREATE_PR: &str = "github.create_pr";
pub(crate) const OP_CREATE_ISSUE: &str = "github.create_issue";
pub(crate) const OP_COMMENT_ISSUE: &str = "github.comment_issue";
pub(crate) const OP_MERGE_PR: &str = "github.merge_pr";

const ALLOWED_TOOLS: [(&str, &str); 10] = [
    ("github_whoami", "Read-only check; no approval required."),
    ("github_get_file", "Room-scoped read; no approval required."),
    ("github_list_prs", "Room-scoped read; no approval required."),
    ("github_read_pr", "Room-scoped read; no approval required."),
    (
        "github_list_issues",
        "Room-scoped read; no approval required.",
    ),
    ("github_read_issue", "Room-scoped read; no approval required."),
    (
        "github_create_pr",
        "Room-scoped write for your <session> or pushed <session>-<topic> branch (root may also open from any room session's branch); requires approval via op (root runs without asking).",
    ),
    (
        "github_create_issue",
        "Room-scoped write; requires approval via op (root runs without asking).",
    ),
    (
        "github_comment_issue",
        "Room-scoped write; requires approval via op (root runs without asking).",
    ),
    (
        "github_merge_pr",
        "Room-scoped merge; root-only via op (non-root callers are refused).",
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreatePrArgs {
    pub owner: String,
    pub repo: String,
    pub title: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateIssueArgs {
    pub owner: String,
    pub repo: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommentIssueArgs {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergePrArgs {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RepoArgs {
    owner: String,
    repo: String,
}

struct WriteSubmission {
    kind: &'static str,
    args: Value,
    summary: String,
    card_title: String,
    card_body: String,
    card_details: Value,
    done_summary: fn(&Value) -> String,
    pending_summary: &'static str,
}

pub(crate) fn is_github_tool(name: &str) -> bool {
    name.starts_with("github_")
}

pub(crate) fn is_github_op_kind(kind: &str) -> bool {
    matches!(
        kind,
        OP_CREATE_PR | OP_CREATE_ISSUE | OP_COMMENT_ISSUE | OP_MERGE_PR
    )
}

pub(crate) fn filter_tool_defs(stock: &[ToolDef]) -> Vec<ToolDef> {
    stock
        .iter()
        .filter_map(|def| {
            let (_, note) = ALLOWED_TOOLS.iter().find(|(name, _)| *name == def.name)?;
            let mut out = def.clone();
            let desc = out.description.trim_end();
            out.description = if desc.is_empty() {
                (*note).to_owned()
            } else {
                format!("{desc} {note}")
            };
            Some(out)
        })
        .collect()
}

pub(crate) async fn invoke_tool<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    match invoke_inner(host, room_id, session_id, tool_name, arguments).await {
        Ok(res) => res,
        Err(err) => err_tool(&err.code, &err.message),
    }
}

async fn invoke_inner<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    match tool_name {
        "github_whoami" => delegate_read(host, session_id, tool_name, arguments).await,
        "github_get_file"
        | "github_list_prs"
        | "github_read_pr"
        | "github_list_issues"
        | "github_read_issue" => {
            let repo_args: RepoArgs = decode(arguments.clone())?;
            let full = canonical_repo(&repo_args.owner, &repo_args.repo)?;
            require_room_repo(host, room_id, &full).await?;
            delegate_read(host, session_id, tool_name, arguments).await
        }
        "github_create_pr" => submit_create_pr(host, room_id, session_id, decode(arguments)?).await,
        "github_create_issue" => {
            submit_create_issue(host, room_id, session_id, decode(arguments)?).await
        }
        "github_comment_issue" => {
            submit_comment_issue(host, room_id, session_id, decode(arguments)?).await
        }
        "github_merge_pr" => submit_merge_pr(host, room_id, session_id, decode(arguments)?).await,
        other => Err(HostError::new(
            "tool_disabled",
            format!("tool '{other}' is disabled"),
        )),
    }
}

async fn delegate_read<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    call_json(host, services::GITHUB, "invoke_tool", &req).await
}

async fn submit_create_pr<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: CreatePrArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    verify_pr_head_ownership(host, room_id, session_id, &full, &args.head).await?;
    let base = args.base.as_deref().unwrap_or("main");
    let sub = WriteSubmission {
        kind: OP_CREATE_PR,
        args: serde_json::to_value(&args).map_err(|e| HostError::new("encode", e.to_string()))?,
        summary: format!("open PR on {full} ({} -> {base}): {}", args.head, args.title),
        card_title: format!("Open PR on {full}"),
        card_body: format!("{} -> {base}: {}", args.head, args.title),
        card_details: json!({
            "repo": full,
            "head": args.head,
            "base": base,
            "title": args.title,
            "body": args.body.as_deref().unwrap_or(""),
            "draft": args.draft.unwrap_or(false),
        }),
        done_summary: |out| {
            let num = out["number"].as_u64().unwrap_or(0);
            format!("Opened PR #{num}")
        },
        pending_summary: "github_create_pr pending approval",
    };
    submit_write(host, room_id, session_id, sub).await
}

async fn submit_create_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: CreateIssueArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    let sub = WriteSubmission {
        kind: OP_CREATE_ISSUE,
        args: serde_json::to_value(&args).map_err(|e| HostError::new("encode", e.to_string()))?,
        summary: format!("create issue on {full}: {}", args.title),
        card_title: format!("Create issue on {full}"),
        card_body: args.title.clone(),
        card_details: json!({
            "repo": full,
            "title": args.title,
            "body": args.body.as_deref().unwrap_or(""),
            "labels": args.labels.as_deref().unwrap_or(&[]),
        }),
        done_summary: |out| {
            let num = out["number"].as_u64().unwrap_or(0);
            format!("Created issue #{num}")
        },
        pending_summary: "github_create_issue pending approval",
    };
    submit_write(host, room_id, session_id, sub).await
}

async fn submit_comment_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: CommentIssueArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    let sub = WriteSubmission {
        kind: OP_COMMENT_ISSUE,
        args: serde_json::to_value(&args).map_err(|e| HostError::new("encode", e.to_string()))?,
        summary: format!("comment on {full}#{}", args.number),
        card_title: format!("Comment on {full}#{}", args.number),
        card_body: args.body.chars().take(160).collect(),
        card_details: json!({
            "repo": full,
            "number": args.number,
            "body": args.body,
        }),
        done_summary: |_| "Posted GitHub comment".to_owned(),
        pending_summary: "github_comment_issue pending approval",
    };
    submit_write(host, room_id, session_id, sub).await
}

async fn submit_merge_pr<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: MergePrArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    require_root_session(host, room_id, session_id).await?;
    let method = args.method.as_deref().unwrap_or("squash");
    let sub = WriteSubmission {
        kind: OP_MERGE_PR,
        args: serde_json::to_value(&args).map_err(|e| HostError::new("encode", e.to_string()))?,
        summary: format!("merge {full}#{} ({method})", args.number),
        card_title: format!("Merge {full}#{}", args.number),
        card_body: format!("Merge PR #{} via {method}", args.number),
        card_details: json!({
            "repo": full,
            "number": args.number,
            "method": method,
        }),
        done_summary: |_| "Merged pull request".to_owned(),
        pending_summary: "github_merge_pr pending approval",
    };
    submit_write(host, room_id, session_id, sub).await
}

async fn submit_write<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    sub: WriteSubmission,
) -> Result<InvokeToolRes, HostError> {
    let payload = json!({
        "plugin_id": ID,
        "kind": sub.kind,
        "room_id": room_id,
        "actor": Principal::session(session_id),
        "args": sub.args,
        "summary": sub.summary,
        "class": "delegated",
        "execute_service": SERVICE,
        "card": {
            "title": sub.card_title,
            "body": sub.card_body,
            "details": sub.card_details,
        }
    });
    let Ok(value) = host.emit_intercept(TOPIC_APPROVAL_CHECK, payload).await else {
        return Err(approval_unavailable_error());
    };
    let Some(op) = value.get("operation") else {
        return Err(approval_unavailable_error());
    };
    match op.get("state").and_then(Value::as_str) {
        Some("done") => {
            let output = op
                .get("result")
                .and_then(|r| r.get("output"))
                .cloned()
                .unwrap_or(Value::Null);
            let summary = (sub.done_summary)(&output);
            let pretty = serde_json::to_string_pretty(&output).unwrap_or_default();
            Ok(ok_tool(&summary, pretty))
        }
        Some("pending") => {
            let op_id = op.get("id").and_then(Value::as_str).unwrap_or("unknown");
            let receipt = json!({ "ok": true, "status": "pending_approval", "op_id": op_id });
            Ok(ok_tool(sub.pending_summary, receipt.to_string()))
        }
        Some("denied") => Err(denied_op_error(op)),
        Some("failed") => Err(failed_op_error(op)),
        _ => Err(approval_unavailable_error()),
    }
}

pub(crate) fn canonical_repo(owner: &str, repo: &str) -> Result<String, HostError> {
    if owner.is_empty() || repo.is_empty() || owner.contains('/') || repo.contains('/') {
        return Err(HostError::new(
            "invalid_argument",
            "owner and repo must be non-empty repository path segments",
        ));
    }
    let full = format!("{owner}/{repo}");
    if split_repo(&full).is_none() {
        return Err(HostError::new(
            "invalid_argument",
            "owner and repo must form a valid owner/name repository",
        ));
    }
    Ok(full)
}

pub(crate) async fn verify_pr_head_ownership<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    full_repo: &str,
    head: &str,
) -> Result<(), HostError> {
    validate_branch(head)?;
    let meta = ops::load_meta(host, room_id).await?;
    if meta.root_session_id == session_id {
        let Some(room_tree) = store::get_stored_tree(host, room_id).await? else {
            return Err(HostError::new("unauthorized", "room not found"));
        };
        let is_open = room_tree
            .sessions
            .get(session_id)
            .is_some_and(|sess| sess.state != SessionState::Closed);
        if is_open {
            let matches_room_session = room_tree.sessions.values().any(|sess| {
                let name = sess.name.trim();
                (is_valid_git_branch(name) && is_allowed_push_branch(name, head))
                    || is_allowed_push_branch(&format!("dyna/{}", sess.id), head)
            });
            if matches_room_session {
                return Ok(());
            }
            return Err(HostError::new(
                "branch_not_allowed",
                format!(
                    "PR head '{head}' does not match any session branch in this room (expected <session> or <session>-<topic>)"
                ),
            ));
        }
    }
    verify_own_pr_head(host, session_id, full_repo, head).await
}

async fn verify_own_pr_head<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    full_repo: &str,
    head: &str,
) -> Result<(), HostError> {
    let key = push_binding_key(session_id, full_repo);
    let Some(binding) = store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &key).await?
    else {
        return Err(HostError::new(
            "checkout_unbound",
            format!(
                "no checkout binding for '{full_repo}' in this session; hydrate and push a branch before opening a PR"
            ),
        ));
    };
    if binding.session_id != session_id {
        return Err(HostError::new(
            "checkout_unbound",
            format!("checkout binding for '{full_repo}' does not belong to this session"),
        ));
    }
    if !is_allowed_push_branch(&binding.branch, head) {
        return Err(HostError::new(
            "branch_not_allowed",
            format!(
                "PR head '{head}' is not allowed for this session (allowed: '{}' or a pushed '{}-<topic>' branch)",
                binding.branch, binding.branch
            ),
        ));
    }
    if head != binding.branch {
        let branch_key = push_branch_key(session_id, full_repo, head);
        let pushed = store::get_kv::<_, BranchPushState>(host, NS_PUSH_BRANCH, &branch_key).await?;
        if pushed.is_none() {
            return Err(HostError::new(
                "branch_not_owned",
                format!(
                    "topic branch '{head}' has not been pushed by this session; push it first before opening a PR"
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn require_root_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let meta = ops::load_meta(host, room_id).await?;
    let Some(room_tree) = store::get_stored_tree(host, room_id).await? else {
        return Err(HostError::new("unauthorized", "room not found"));
    };
    let is_open = room_tree
        .sessions
        .get(session_id)
        .is_some_and(|sess| sess.state != SessionState::Closed);
    if !is_open || meta.root_session_id != session_id {
        return Err(HostError::new(
            "forbidden",
            "only the room's root may merge pull requests",
        ));
    }
    Ok(())
}
