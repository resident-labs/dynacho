use dyna_room::repo::split_repo;
use dyna_room::types::SessionState;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::hydrate::{CheckoutBinding, NS_PUSH_BINDING, is_valid_git_branch, push_binding_key};
use crate::manifest::TOPIC_GITHUB_CREATED;
use crate::ops;
use crate::push::require_room_repo;
use crate::push_store::{
    BranchPushState, NS_PUSH_BRANCH, is_allowed_push_branch, push_branch_key, validate_branch,
};
use crate::store;
use crate::tools::{err_tool, ok_tool};

pub(crate) const OP_CREATE_PR: &str = "github.create_pr";
pub(crate) const OP_CREATE_ISSUE: &str = "github.create_issue";
pub(crate) const OP_COMMENT_ISSUE: &str = "github.comment_issue";
pub(crate) const OP_MERGE_PR: &str = "github.merge_pr";

const ALLOWED_TOOLS: [(&str, &str); 10] = [
    ("github_whoami", "Read-only check."),
    ("github_get_file", "Room-scoped read."),
    ("github_list_prs", "Room-scoped read."),
    ("github_read_pr", "Room-scoped read."),
    ("github_list_issues", "Room-scoped read."),
    ("github_read_issue", "Room-scoped read."),
    (
        "github_create_pr",
        "Room-scoped write for your <session> or pushed <session>-<topic> branch (root may also open from any room session's branch).",
    ),
    ("github_create_issue", "Room-scoped write."),
    ("github_comment_issue", "Room-scoped write."),
    (
        "github_merge_pr",
        "Room-scoped merge; root-only (non-root callers are refused).",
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

struct CreatedEvent<'a> {
    room_id: &'a str,
    session_id: &'a str,
    repo: &'a str,
    kind: &'a str,
    item: &'a Value,
}

pub(crate) fn is_github_tool(name: &str) -> bool {
    name.starts_with("github_")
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
        "github_create_pr" => run_create_pr(host, room_id, session_id, decode(arguments)?).await,
        "github_create_issue" => {
            run_create_issue(host, room_id, session_id, decode(arguments)?).await
        }
        "github_comment_issue" => run_comment_issue(host, room_id, decode(arguments)?).await,
        "github_merge_pr" => run_merge_pr(host, room_id, session_id, decode(arguments)?).await,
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

async fn run_create_pr<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: CreatePrArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    verify_pr_head_ownership(host, room_id, session_id, &full, &args.head).await?;
    let result = host
        .call(services::GITHUB, "create_pr", encode_args(&args)?)
        .await?;
    emit_created_best_effort(
        host,
        CreatedEvent {
            room_id,
            session_id,
            repo: &full,
            kind: "pr",
            item: &result,
        },
    )
    .await;
    let num = result["number"].as_u64().unwrap_or(0);
    let pretty = serde_json::to_string_pretty(&result).unwrap_or_default();
    Ok(ok_tool(&format!("Opened PR #{num}"), pretty))
}

async fn run_create_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    args: CreateIssueArgs,
) -> Result<InvokeToolRes, HostError> {
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, room_id, &full).await?;
    let result = host
        .call(services::GITHUB, "create_issue", encode_args(&args)?)
        .await?;
    emit_created_best_effort(
        host,
        CreatedEvent {
            room_id,
            session_id,
            repo: &full,
            kind: "issue",
            item: &result,
        },
    )
    .await;
    let num = result["number"].as_u64().unwrap_or(0);
    let pretty = serde_json::to_string_pretty(&result).unwrap_or_default();
    Ok(ok_tool(&format!("Created issue #{num}"), pretty))
}

async fn run_comment_issue<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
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
    let result = host
        .call(services::GITHUB, "comment_issue", encode_args(&args)?)
        .await?;
    let pretty = serde_json::to_string_pretty(&result).unwrap_or_default();
    Ok(ok_tool("Posted GitHub comment", pretty))
}

async fn run_merge_pr<H: Host + ?Sized>(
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
    let result = host
        .call(services::GITHUB, "merge_pr", encode_args(&args)?)
        .await?;
    let pretty = serde_json::to_string_pretty(&result).unwrap_or_default();
    Ok(ok_tool("Merged pull request", pretty))
}

fn encode_args<T: Serialize>(args: &T) -> Result<Value, HostError> {
    serde_json::to_value(args).map_err(|err| HostError::new("encode", err.to_string()))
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
