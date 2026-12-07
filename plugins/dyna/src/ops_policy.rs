use nacho_kernel::{InterceptOutcome, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::github_tools::{
    CommentIssueArgs, CreateIssueArgs, CreatePrArgs, MergePrArgs, OP_COMMENT_ISSUE,
    OP_CREATE_ISSUE, OP_CREATE_PR, OP_MERGE_PR, canonical_repo, require_root_session,
    verify_pr_head_ownership,
};
use crate::host::{Host, HostError, decode};
use crate::push::{
    PUSH_OP_KIND, PushToolReq, count_entries, prepare_push, require_room_repo,
    resolve_commit_message, summarize_paths, validate_exported_entries,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClassifyPayload {
    room_id: String,
    session_id: String,
    tool_name: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    decision: Option<Value>,
}

struct GateSpec {
    kind: &'static str,
    summary: String,
    card_title: String,
    card_body: String,
    card_details: Value,
    snapshot: Option<String>,
}

pub(crate) async fn classify<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    data: Payload,
) -> Result<InterceptOutcome, KernelError> {
    let payload: ClassifyPayload = data.parse_json()?;
    match payload.tool_name.as_str() {
        "github_create_pr" => match classify_create_pr(host, &payload).await {
            Ok(spec) => halt_gate(payload, spec),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        "github_create_issue" => match classify_create_issue(host, &payload).await {
            Ok(spec) => halt_gate(payload, spec),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        "github_comment_issue" => match classify_comment_issue(host, &payload).await {
            Ok(spec) => halt_gate(payload, spec),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        "github_merge_pr" => match classify_merge_pr(host, &payload).await {
            Ok(spec) => halt_gate(payload, spec),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        dyna_room::tools::PUSH_TOOL => match classify_push(state, host, &payload).await {
            Ok(Some(spec)) => halt_gate(payload, spec),
            Ok(None) => Ok(InterceptOutcome::Pass(data)),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        _ => Ok(InterceptOutcome::Pass(data)),
    }
}

async fn classify_create_pr<H: Host + ?Sized>(
    host: &H,
    payload: &ClassifyPayload,
) -> Result<GateSpec, HostError> {
    let args: CreatePrArgs = decode(payload.arguments.clone())?;
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, &payload.room_id, &full).await?;
    verify_pr_head_ownership(host, &payload.room_id, &payload.session_id, &full, &args.head)
        .await?;
    let base = args.base.as_deref().unwrap_or("main");
    Ok(GateSpec {
        kind: OP_CREATE_PR,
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
        snapshot: None,
    })
}

async fn classify_create_issue<H: Host + ?Sized>(
    host: &H,
    payload: &ClassifyPayload,
) -> Result<GateSpec, HostError> {
    let args: CreateIssueArgs = decode(payload.arguments.clone())?;
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, &payload.room_id, &full).await?;
    Ok(GateSpec {
        kind: OP_CREATE_ISSUE,
        summary: format!("create issue on {full}: {}", args.title),
        card_title: format!("Create issue on {full}"),
        card_body: args.title.clone(),
        card_details: json!({
            "repo": full,
            "title": args.title,
            "body": args.body.as_deref().unwrap_or(""),
            "labels": args.labels.as_deref().unwrap_or(&[]),
        }),
        snapshot: None,
    })
}

async fn classify_comment_issue<H: Host + ?Sized>(
    host: &H,
    payload: &ClassifyPayload,
) -> Result<GateSpec, HostError> {
    let args: CommentIssueArgs = decode(payload.arguments.clone())?;
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, &payload.room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    Ok(GateSpec {
        kind: OP_COMMENT_ISSUE,
        summary: format!("comment on {full}#{}", args.number),
        card_title: format!("Comment on {full}#{}", args.number),
        card_body: args.body.chars().take(160).collect(),
        card_details: json!({
            "repo": full,
            "number": args.number,
            "body": args.body,
        }),
        snapshot: None,
    })
}

async fn classify_merge_pr<H: Host + ?Sized>(
    host: &H,
    payload: &ClassifyPayload,
) -> Result<GateSpec, HostError> {
    let args: MergePrArgs = decode(payload.arguments.clone())?;
    let full = canonical_repo(&args.owner, &args.repo)?;
    require_room_repo(host, &payload.room_id, &full).await?;
    if args.number == 0 {
        return Err(HostError::new(
            "invalid_argument",
            "number must be a positive integer",
        ));
    }
    require_root_session(host, &payload.room_id, &payload.session_id).await?;
    let method = args.method.as_deref().unwrap_or("squash");
    Ok(GateSpec {
        kind: OP_MERGE_PR,
        summary: format!("merge {full}#{} ({method})", args.number),
        card_title: format!("Merge {full}#{}", args.number),
        card_body: format!("Merge PR #{} via {method}", args.number),
        card_details: json!({
            "repo": full,
            "number": args.number,
            "method": method,
        }),
        snapshot: None,
    })
}

async fn classify_push<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    payload: &ClassifyPayload,
) -> Result<Option<GateSpec>, HostError> {
    let req: PushToolReq = decode(payload.arguments.clone())?;
    let prepared = prepare_push(state, host, &payload.room_id, &payload.session_id, &req).await?;
    if prepared.exported.entries.is_empty() {
        return Ok(None);
    }
    validate_exported_entries(&prepared.exported.entries)?;
    let (file_count, delete_count) = count_entries(&prepared.exported.entries);
    let path_summary = summarize_paths(&prepared.exported.entries);
    let short_tree = &prepared.exported.snapshot_tree_sha[..12];
    let commit_message =
        resolve_commit_message(req.message.as_deref(), &prepared.exported.commit_subjects);
    let mut body = format!("{file_count} file(s), {delete_count} deletion(s), tree {short_tree}");
    if path_summary.omitted > 0 {
        body.push_str(&format!(", +{} more omitted", path_summary.omitted));
    }
    body.push_str(". Approval covers the workspace as of the retry.");
    let mut details = json!({
        "repo": prepared.ready.binding.repo,
        "branch": req.branch,
        "create_branch": prepared.base.create_branch,
        "parent_sha": prepared.base.parent_sha,
        "snapshot_tree_sha": prepared.exported.snapshot_tree_sha,
        "paths": path_summary.paths,
        "message": commit_message,
    });
    if !path_summary.deleted.is_empty()
        && let Some(map) = details.as_object_mut()
    {
        map.insert("deleted".to_owned(), json!(path_summary.deleted));
    }
    let snapshot = json!({
        "repo": prepared.ready.binding.repo,
        "branch": req.branch,
        "create_branch": prepared.base.create_branch,
        "parent_sha": prepared.base.parent_sha,
        "base_tree_sha": prepared.base.base_tree_sha,
        "snapshot_tree_sha": prepared.exported.snapshot_tree_sha,
        "message": commit_message,
    })
    .to_string();
    Ok(Some(GateSpec {
        kind: PUSH_OP_KIND,
        summary: format!(
            "push {short_tree} ({file_count} file(s), {delete_count} deletion(s)) to {}:{}",
            prepared.ready.binding.repo, req.branch
        ),
        card_title: format!("Push to {} ({})", prepared.ready.binding.repo, req.branch),
        card_body: body,
        card_details: details,
        snapshot: Some(snapshot),
    }))
}

fn halt_gate(mut payload: ClassifyPayload, spec: GateSpec) -> Result<InterceptOutcome, KernelError> {
    let mut gate = json!({
        "kind": spec.kind,
        "class": "delegated",
        "summary": spec.summary,
        "card": {
            "title": spec.card_title,
            "body": spec.card_body,
            "details": spec.card_details,
        },
    });
    if let Some(snapshot) = spec.snapshot
        && let Some(map) = gate.as_object_mut()
    {
        map.insert("snapshot".to_owned(), json!(snapshot));
    }
    payload.decision = Some(json!({ "gate": gate }));
    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
}

fn halt_refuse(
    mut payload: ClassifyPayload,
    code: &str,
    message: String,
) -> Result<InterceptOutcome, KernelError> {
    payload.decision = Some(json!({
        "refuse": {
            "code": code,
            "message": message,
        }
    }));
    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
}
