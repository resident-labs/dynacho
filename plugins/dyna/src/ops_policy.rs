use dyna_room::types::Principal;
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
use crate::ops::{self, CloseSessionReq, MoveSessionReq};
use crate::ops_sessions;
use crate::profile::{self, SetProfileReq};
use crate::push::{
    PUSH_OP_KIND, PushToolReq, count_entries, prepare_push, require_room_repo,
    resolve_commit_message, summarize_paths, validate_exported_entries,
};
use crate::tools::{self, SessionToolArgs};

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
            Ok(decision) => halt_decision(payload, decision),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        "session" => match classify_session(host, &payload).await {
            Ok(Some(spec)) => halt_gate(payload, spec),
            Ok(None) => Ok(InterceptOutcome::Pass(data)),
            Err(err) => halt_refuse(payload, &err.code, err.message),
        },
        _ => Ok(InterceptOutcome::Pass(data)),
    }
}

async fn classify_session<H: Host + ?Sized>(
    host: &H,
    payload: &ClassifyPayload,
) -> Result<Option<GateSpec>, HostError> {
    let args: SessionToolArgs = decode(payload.arguments.clone())?;
    let caller = Principal::session(&payload.session_id);
    match args.action.as_str() {
        "list" => Ok(None),
        "start" => classify_session_start(host, &payload.room_id, &caller, args).await,
        "close" => classify_session_close(host, &payload.room_id, &caller, args).await,
        "move" => classify_session_move(host, &payload.room_id, &caller, args).await,
        "set_profile" => classify_session_set_profile(host, &payload.room_id, &caller, args).await,
        other => Err(HostError::new(
            "invalid_args",
            format!("unsupported session action '{other}'"),
        )),
    }
}

async fn classify_session_start<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    caller: &Principal,
    args: SessionToolArgs,
) -> Result<Option<GateSpec>, HostError> {
    let req = tools::start_req(room_id, args)?;
    let meta = ops::load_meta(host, room_id).await?;
    if meta.approval_required && req.branch.is_some() && req.repo.is_none() {
        return Err(HostError::new(
            "repo_required",
            "specify repo for a branch handoff in an approval-required room",
        ));
    }
    let (parent_id, repo) = ops_sessions::validate_start_session(host, caller, &req, &meta).await?;
    if !meta.approval_required {
        return Ok(None);
    }
    let mut snapshot = json!({ "parent": parent_id });
    let mut details = json!({
        "room_id": room_id,
        "name": req.name,
        "profile": req.profile,
        "parent": req.parent,
        "goal": req.goal,
    });
    if let Some(repo) = repo {
        snapshot["repo"] = json!(repo);
        snapshot["branch"] = json!(req.branch);
        details["repo"] = json!(repo);
        details["branch"] = json!(req.branch);
    }
    Ok(Some(GateSpec {
        kind: "session.start",
        summary: format!("session.start '{}' in {room_id}", req.name),
        card_title: format!("Start session '{}'", req.name),
        card_body: format!("Profile: {}", req.profile),
        card_details: details,
        snapshot: Some(snapshot.to_string()),
    }))
}

async fn classify_session_close<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    caller: &Principal,
    args: SessionToolArgs,
) -> Result<Option<GateSpec>, HostError> {
    let session_id = args
        .session
        .ok_or_else(|| HostError::new("invalid_args", "session.close requires session"))?;
    let req = CloseSessionReq {
        room_id: room_id.to_owned(),
        session_id,
    };
    let tree = ops::load_tree(host, room_id).await?;
    let (target_id, order) = ops_sessions::close_plan(&tree, caller, &req)?;
    let has_active_work = ops_sessions::any_active_work(host, &order).await?;
    let meta = ops::load_meta(host, room_id).await?;
    if !meta.approval_required && !has_active_work {
        return Ok(None);
    }
    let mut sorted_order = order.clone();
    sorted_order.sort();
    let snapshot = json!({
        "target": target_id,
        "order": sorted_order,
        "has_active_work": has_active_work,
    })
    .to_string();
    Ok(Some(GateSpec {
        kind: "session.close",
        summary: format!("session.close '{target_id}' in {room_id}"),
        card_title: format!("Close session '{target_id}'"),
        card_body: format!("Sessions to close: {}", order.len()),
        card_details: json!({
            "room_id": room_id,
            "session_id": target_id,
            "order": order,
            "has_active_work": has_active_work,
        }),
        snapshot: Some(snapshot),
    }))
}

async fn classify_session_move<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    caller: &Principal,
    args: SessionToolArgs,
) -> Result<Option<GateSpec>, HostError> {
    let session_id = args
        .session
        .ok_or_else(|| HostError::new("invalid_args", "session.move requires session"))?;
    let new_parent = args
        .new_parent
        .ok_or_else(|| HostError::new("invalid_args", "session.move requires new_parent"))?;
    let req = MoveSessionReq {
        room_id: room_id.to_owned(),
        session_id,
        new_parent,
    };
    let (target_id, parent_id) = ops_sessions::validate_move_session(host, caller, &req).await?;
    let meta = ops::load_meta(host, room_id).await?;
    if !meta.approval_required {
        return Ok(None);
    }
    let snapshot = json!({ "target": target_id, "new_parent": parent_id }).to_string();
    Ok(Some(GateSpec {
        kind: "session.move",
        summary: format!("session.move '{target_id}' to '{parent_id}' in {room_id}"),
        card_title: format!("Move session '{target_id}'"),
        card_body: format!("New parent: {parent_id}"),
        card_details: json!({
            "room_id": room_id,
            "session_id": target_id,
            "new_parent": parent_id,
        }),
        snapshot: Some(snapshot),
    }))
}

async fn classify_session_set_profile<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    caller: &Principal,
    args: SessionToolArgs,
) -> Result<Option<GateSpec>, HostError> {
    let session_id = args
        .session
        .ok_or_else(|| HostError::new("invalid_args", "session.set_profile requires session"))?;
    let name = args
        .profile
        .ok_or_else(|| HostError::new("invalid_args", "session.set_profile requires profile"))?;
    let req = SetProfileReq {
        room_id: room_id.to_owned(),
        session_id,
        profile: name,
    };
    let (target_id, profile_name) = profile::validate_set_profile(host, caller, &req).await?;
    let snapshot = json!({ "target": target_id, "profile": profile_name }).to_string();
    Ok(Some(GateSpec {
        kind: profile::SET_PROFILE_KIND,
        summary: format!("session.set_profile '{target_id}' -> '{profile_name}' in {room_id}"),
        card_title: format!("Set profile for '{target_id}'"),
        card_body: format!("Profile: {profile_name}"),
        card_details: json!({
            "room_id": room_id,
            "session_id": target_id,
            "profile": profile_name,
        }),
        snapshot: Some(snapshot),
    }))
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
) -> Result<Value, HostError> {
    let req: PushToolReq = decode(payload.arguments.clone())?;
    let prepared = prepare_push(state, host, &payload.room_id, &payload.session_id, &req).await?;
    if prepared.exported.entries.is_empty() {
        let output = prepared.nothing_to_push(&req.branch);
        return Ok(json!({ "complete": tools::ok_tool("nothing to push", output.to_string()) }));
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
    body.push_str(". To use this approval, retry with the snapshot shown here.");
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
    let snapshot = prepared.checked_snapshot(&req, &commit_message)?;
    let mut gate = gate_json(GateSpec {
        kind: PUSH_OP_KIND,
        summary: format!(
            "push {short_tree} ({file_count} file(s), {delete_count} deletion(s)) to {}:{}",
            prepared.ready.binding.repo, req.branch
        ),
        card_title: format!("Push to {} ({})", prepared.ready.binding.repo, req.branch),
        card_body: body,
        card_details: details,
        snapshot: Some(snapshot.clone()),
    });
    if req.expected_snapshot.is_none() {
        gate["approval_precondition"] = snapshot_retry(&payload.arguments, snapshot);
    }
    Ok(json!({ "gate": gate }))
}

fn snapshot_retry(arguments: &Value, snapshot: String) -> Value {
    let mut retry = arguments.clone();
    retry["expected_snapshot"] = json!(snapshot);
    let output = json!({ "status": "snapshot_required", "retry_arguments": retry });
    json!(tools::ok_tool(
        "retry push with the supplied snapshot to request approval",
        output.to_string(),
    ))
}

fn halt_gate(payload: ClassifyPayload, spec: GateSpec) -> Result<InterceptOutcome, KernelError> {
    halt_decision(payload, json!({ "gate": gate_json(spec) }))
}

fn gate_json(spec: GateSpec) -> Value {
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
    gate
}

fn halt_decision(mut payload: ClassifyPayload, decision: Value) -> Result<InterceptOutcome, KernelError> {
    payload.decision = Some(decision);
    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
}

fn halt_refuse(
    payload: ClassifyPayload,
    code: &str,
    message: String,
) -> Result<InterceptOutcome, KernelError> {
    halt_decision(payload, json!({
        "refuse": {
            "code": code,
            "message": message,
        }
    }))
}
