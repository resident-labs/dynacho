use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_room::repo::split_repo;
use dyna_room::types::Principal;
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::attachments::{
    ComputeExportTransfer, ExportWorkspaceChangesReq, ExportWorkspaceChangesRes,
    ExportedChangeEntry, MarkWorkspacePublishedReq, WorkspaceIdentityReq, WorkspaceRelPath,
};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE, TOPIC_APPROVAL_CHECK};
use crate::ops::{self, ExecuteApprovedReq};
use crate::store;

pub(crate) const PUSH_OP_KIND: &str = "github.push";
pub(crate) const NS_PUSH_BINDING: &str = "dyna_rooms_push_binding";
pub(crate) const NS_PUSH_PENDING: &str = "dyna_rooms_push_pending";

pub(crate) const MAX_PUSH_ENTRIES: usize = 200;
pub(crate) const MAX_PUSH_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_PUSH_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_CARD_PATHS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutBinding {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub repo: String,
    pub branch: String,
    pub github_parent_sha: String,
    pub expected_base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_head_sha: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushToolReq {
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub create_branch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingPush {
    pending_id: String,
    room_id: String,
    session_id: String,
    provider_id: String,
    service: String,
    workspace_id: String,
    generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_subpath: Option<String>,
    repo: String,
    branch: String,
    create_branch: bool,
    message: String,
    parent_sha: String,
    expected_tree_sha: String,
    base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    entries: Vec<ExportedChangeEntry>,
}

#[derive(Debug, Deserialize)]
struct ApprovedPushArgs {
    pending_id: String,
}

#[derive(Debug, Deserialize)]
struct CommitFilesReceipt {
    #[serde(default)]
    commit_sha: String,
    #[serde(default)]
    tree_sha: String,
    #[serde(default)]
    parent_sha: String,
}

#[derive(Debug, Serialize)]
struct PushSuccessRes {
    ok: bool,
    status: &'static str,
    repo: String,
    branch: String,
    commit_sha: String,
    tree_sha: String,
    parent_sha: String,
    files_committed: usize,
    files_deleted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    gc_pin_warning: Option<String>,
}

struct LiveComputeSession<'a> {
    transfer: &'a dyn ComputeExportTransfer,
    provider_id: String,
    service: String,
    generation: String,
    workspace_id: String,
}

pub(crate) async fn bind_checkout<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    binding: CheckoutBinding,
) -> Result<(), HostError> {
    if session_id.trim().is_empty() || binding.workspace_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "session_id and workspace_id are required",
        ));
    }
    validate_repo(&binding.repo)?;
    validate_branch(&binding.branch)?;
    validate_hex_sha(&binding.github_parent_sha, "github_parent_sha")?;
    validate_hex_sha(&binding.expected_base_tree_sha, "expected_base_tree_sha")?;
    if let Some(head) = binding.last_head_sha.as_deref() {
        validate_hex_sha(head, "last_head_sha")?;
    }
    if let Some(subpath) = binding.repo_subpath.as_deref() {
        let _ = WorkspaceRelPath::parse(subpath)?;
    }
    let key = binding_key(session_id, &binding.workspace_id, &binding.repo, &binding.branch)?;
    store::put_kv(host, NS_PUSH_BINDING, &key, &binding).await
}

pub(crate) async fn push_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    req: PushToolReq,
) -> Result<Value, HostError> {
    validate_repo(&req.repo)?;
    validate_branch(&req.branch)?;
    require_room_repo(host, room_id, &req.repo).await?;
    let live = resolve_live_compute(state, host, session_id).await?;
    let binding = load_binding(host, session_id, &live.workspace_id, &req.repo, &req.branch).await?;
    let exported = export_changes(&live, session_id, &binding).await?;
    if exported.entries.is_empty() {
        return Ok(json!({
            "ok": true,
            "status": "nothing_to_push",
            "repo": req.repo,
            "branch": req.branch,
        }));
    }
    let pending = freeze_pending_push((room_id, session_id), &live, &binding, &req, exported)?;
    store::put_kv(host, NS_PUSH_PENDING, &pending.pending_id, &pending).await?;
    submit_push_approval(host, &pending).await
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!("execute_approved requested_by '{}' is not '{ID}'", req.requested_by),
        ));
    }
    let args: ApprovedPushArgs = decode(req.args)?;
    let pending = store::get_kv::<_, PendingPush>(host, NS_PUSH_PENDING, &args.pending_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "pending push payload not found"))?;
    if pending.room_id != req.room_id
        || req.actor.session_id() != Some(pending.session_id.as_str())
    {
        return Err(HostError::new(
            "forbidden",
            "approved push does not match the original room or session",
        ));
    }
    let gate_key = format!("push:{}:{}", pending.session_id, pending.workspace_id);
    let _hold = state.gate(&gate_key).hold_owned().await;
    run_frozen_push(state, host, &pending).await
}

async fn run_frozen_push<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    pending: &PendingPush,
) -> Result<Value, HostError> {
    require_room_repo(host, &pending.room_id, &pending.repo).await?;
    let mut binding = load_binding(
        host,
        &pending.session_id,
        &pending.workspace_id,
        &pending.repo,
        &pending.branch,
    )
    .await?;
    verify_binding_matches_pending(&binding, pending)?;
    let (file_count, delete_count) = count_entries(&pending.entries);
    let payload = build_commit_payload(pending)?;
    let receipt = invoke_commit_files(host, pending, payload).await?;
    binding.github_parent_sha = receipt.commit_sha.clone();
    binding.expected_base_tree_sha = pending.expected_tree_sha.clone();
    if let Some(head_sha) = pending.head_sha.as_ref() {
        binding.last_head_sha = Some(head_sha.clone());
    }
    let key = binding_key(
        &pending.session_id,
        &pending.workspace_id,
        &pending.repo,
        &pending.branch,
    )?;
    store::put_kv(host, NS_PUSH_BINDING, &key, &binding).await?;
    let _ = store::del_kv(host, NS_PUSH_PENDING, &pending.pending_id).await;
    let gc_pin_warning = mark_published_best_effort(state, pending).await;
    encode(&PushSuccessRes {
        ok: true,
        status: "pushed",
        repo: pending.repo.clone(),
        branch: pending.branch.clone(),
        commit_sha: receipt.commit_sha,
        tree_sha: receipt.tree_sha,
        parent_sha: receipt.parent_sha,
        files_committed: file_count,
        files_deleted: delete_count,
        gc_pin_warning,
    })
}

async fn resolve_awake_pin<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(String, String, Option<String>), HostError> {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let binding: SessionComputeRes = call_json(host, services::COMPUTE, "get_session_compute", &req)
        .await
        .map_err(|_| sandbox_required_error())?;
    let pin = binding.pin.ok_or_else(sandbox_required_error)?;
    let (provider_id, service) = (pin.provider_id.trim(), pin.service.trim());
    if provider_id.is_empty() || service.is_empty() {
        return Err(sandbox_required_error());
    }
    let status_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    let status: ComputeStatus = call_json(host, services::COMPUTE, "status", &status_req)
        .await
        .map_err(|_| compute_unavailable_error())?;
    if status.state != ComputeState::Awake {
        return Err(compute_unavailable_error());
    }
    Ok((provider_id.to_owned(), service.to_owned(), pin.generation))
}

async fn resolve_live_compute<'a, H: Host + ?Sized>(
    state: &'a RoomsState,
    host: &H,
    session_id: &str,
) -> Result<LiveComputeSession<'a>, HostError> {
    let transfer = state.compute_export.as_deref().ok_or_else(|| {
        HostError::new(
            "compute_unavailable",
            "workspace changeset export is not configured on this host",
        )
    })?;
    let (provider_id, service, pinned_gen) = resolve_awake_pin(host, session_id).await?;
    let identity = transfer
        .resolve_workspace_identity(WorkspaceIdentityReq {
            session_id: session_id.to_owned(),
            provider_id: provider_id.clone(),
            service: service.clone(),
            expected_generation: pinned_gen.clone(),
        })
        .await?;
    let (generation, workspace_id) = (identity.generation.trim(), identity.workspace_id.trim());
    if generation.is_empty() || workspace_id.is_empty() {
        return Err(compute_unavailable_error());
    }
    if pinned_gen
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .is_some_and(|expected| expected != generation)
    {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "sandbox generation did not match pinned compute generation",
        ));
    }
    Ok(LiveComputeSession {
        transfer,
        provider_id,
        service,
        generation: generation.to_owned(),
        workspace_id: workspace_id.to_owned(),
    })
}

async fn export_changes(
    live: &LiveComputeSession<'_>,
    session_id: &str,
    binding: &CheckoutBinding,
) -> Result<ExportWorkspaceChangesRes, HostError> {
    let req = ExportWorkspaceChangesReq {
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        repo_subpath: binding.repo_subpath.clone(),
        base_tree_sha: binding.expected_base_tree_sha.clone(),
        base_commit_sha: binding.last_head_sha.clone(),
        expected_generation: live.generation.clone(),
        expected_workspace_id: live.workspace_id.clone(),
        max_entries: MAX_PUSH_ENTRIES,
        max_file_bytes: MAX_PUSH_FILE_BYTES,
        max_total_bytes: MAX_PUSH_TOTAL_BYTES,
    };
    let res = live.transfer.export_workspace_changes(req).await?;
    if res.generation != live.generation || res.workspace_id != live.workspace_id {
        return Err(HostError::new(
            "sandbox_generation_changed",
            "sandbox identity changed during changeset export",
        ));
    }
    if res.base_tree_sha != binding.expected_base_tree_sha {
        return Err(HostError::new(
            "base_tree_mismatch",
            "exported changeset base tree did not match host checkout binding",
        ));
    }
    validate_hex_sha(&res.snapshot_tree_sha, "snapshot_tree_sha")?;
    if let Some(head_sha) = res.head_sha.as_deref() {
        validate_hex_sha(head_sha, "head_sha")?;
    }
    Ok(res)
}

fn freeze_pending_push(
    ids: (&str, &str),
    live: &LiveComputeSession<'_>,
    binding: &CheckoutBinding,
    req: &PushToolReq,
    exported: ExportWorkspaceChangesRes,
) -> Result<PendingPush, HostError> {
    let (room_id, session_id) = ids;
    validate_exported_entries(&exported.entries)?;
    let message = resolve_commit_message(req.message.as_deref(), &exported.commit_subjects);
    let pending_id = store::generate_id("push")?;
    Ok(PendingPush {
        pending_id,
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        workspace_id: live.workspace_id.clone(),
        generation: live.generation.clone(),
        repo_subpath: binding.repo_subpath.clone(),
        repo: req.repo.clone(),
        branch: req.branch.clone(),
        create_branch: req.create_branch,
        message,
        parent_sha: binding.github_parent_sha.clone(),
        expected_tree_sha: exported.snapshot_tree_sha,
        base_tree_sha: binding.expected_base_tree_sha.clone(),
        head_sha: exported.head_sha,
        entries: exported.entries,
    })
}

async fn submit_push_approval<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
) -> Result<Value, HostError> {
    let (file_count, delete_count) = count_entries(&pending.entries);
    let paths = summarize_paths(&pending.entries);
    let short_tree = &pending.expected_tree_sha[..12];
    let summary = format!(
        "push {} ({file_count} file(s), {delete_count} deletion(s)) to {}:{}",
        short_tree, pending.repo, pending.branch
    );
    let payload = json!({
        "plugin_id": ID,
        "kind": PUSH_OP_KIND,
        "room_id": pending.room_id,
        "actor": Principal::session(&pending.session_id),
        "args": {
            "pending_id": pending.pending_id,
            "repo": pending.repo,
            "branch": pending.branch,
            "create_branch": pending.create_branch,
            "parent_sha": pending.parent_sha,
            "expected_tree_sha": pending.expected_tree_sha,
            "files": file_count,
            "deletes": delete_count,
        },
        "summary": summary,
        "class": "delegated",
        "execute_service": SERVICE,
        "card": {
            "title": format!("Push to {} ({})", pending.repo, pending.branch),
            "body": format!("{file_count} file(s), {delete_count} deletion(s), tree {short_tree}"),
            "details": {
                "repo": pending.repo,
                "branch": pending.branch,
                "create_branch": pending.create_branch,
                "parent_sha": pending.parent_sha,
                "snapshot_tree_sha": pending.expected_tree_sha,
                "file_count": file_count,
                "delete_count": delete_count,
                "paths": paths,
                "message": pending.message,
            }
        }
    });
    let Ok(value) = host.emit_intercept(TOPIC_APPROVAL_CHECK, payload).await else {
        let _ = store::del_kv(host, NS_PUSH_PENDING, &pending.pending_id).await;
        return Err(approval_unavailable_error());
    };
    handle_approval_response(host, &pending.pending_id, &value).await
}

async fn handle_approval_response<H: Host + ?Sized>(
    host: &H,
    pending_id: &str,
    value: &Value,
) -> Result<Value, HostError> {
    let Some(op) = value.get("operation") else {
        let _ = store::del_kv(host, NS_PUSH_PENDING, pending_id).await;
        return Err(approval_unavailable_error());
    };
    match op.get("state").and_then(Value::as_str) {
        Some("done") => Ok(op
            .get("result")
            .and_then(|r| r.get("output"))
            .cloned()
            .unwrap_or(Value::Null)),
        Some("pending") => {
            let op_id = op
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Ok(json!({
                "ok": true,
                "status": "pending_approval",
                "op_id": op_id,
            }))
        }
        Some("denied") => {
            let _ = store::del_kv(host, NS_PUSH_PENDING, pending_id).await;
            let reason = op
                .get("decision_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("push approval was denied");
            Err(HostError::new("approval_denied", reason))
        }
        Some("failed") => {
            let _ = store::del_kv(host, NS_PUSH_PENDING, pending_id).await;
            let result = op.get("result");
            let code = result
                .and_then(|r| r.get("cause"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("approval_failed");
            let msg = result
                .and_then(|r| r.get("summary"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("approved push failed");
            Err(HostError::new(code, msg))
        }
        _ => {
            let _ = store::del_kv(host, NS_PUSH_PENDING, pending_id).await;
            Err(approval_unavailable_error())
        }
    }
}

async fn invoke_commit_files<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    payload: Value,
) -> Result<CommitFilesReceipt, HostError> {
    let raw = match host.call(services::GITHUB, "commit_files", payload).await {
        Ok(val) => val,
        Err(err) if is_pre_publish_error(&err.code) => return Err(err),
        Err(err) => {
            return Err(HostError::new(
                "published_unreconciled",
                format!(
                    "commit_files returned an ambiguous error ({}): {}",
                    err.code, err.message
                ),
            ));
        }
    };
    let receipt: CommitFilesReceipt = serde_json::from_value(raw).map_err(|err| {
        HostError::new(
            "published_unreconciled",
            format!("commit_files receipt could not be decoded: {err}"),
        )
    })?;
    if !is_hex_sha(&receipt.commit_sha)
        || receipt.tree_sha != pending.expected_tree_sha
        || receipt.parent_sha != pending.parent_sha
    {
        return Err(HostError::new(
            "published_unreconciled",
            "commit_files receipt did not match expected commit, tree, and parent SHAs",
        ));
    }
    Ok(receipt)
}

async fn mark_published_best_effort(
    state: &RoomsState,
    pending: &PendingPush,
) -> Option<String> {
    let Some(transfer) = state.compute_export.as_deref() else {
        return Some("compute export adapter unavailable for mark_workspace_published".to_owned());
    };
    let req = MarkWorkspacePublishedReq {
        session_id: pending.session_id.clone(),
        provider_id: pending.provider_id.clone(),
        service: pending.service.clone(),
        repo_subpath: pending.repo_subpath.clone(),
        snapshot_tree_sha: pending.expected_tree_sha.clone(),
        expected_generation: pending.generation.clone(),
        expected_workspace_id: pending.workspace_id.clone(),
    };
    match transfer.mark_workspace_published(req).await {
        Ok(_) => None,
        Err(err) => Some(format!(
            "mark_workspace_published failed ({}): {}",
            err.code, err.message
        )),
    }
}

fn build_commit_payload(pending: &PendingPush) -> Result<Value, HostError> {
    let (owner, repo) = split_repo(&pending.repo)
        .ok_or_else(|| HostError::new("invalid_argument", "repo must be owner/name"))?;
    let mut files = Vec::new();
    let mut deleted_paths = Vec::new();
    for entry in &pending.entries {
        match entry {
            ExportedChangeEntry::File {
                path,
                mode,
                bytes_base64,
                ..
            } => {
                files.push(json!({
                    "path": path,
                    "content": bytes_base64,
                    "encoding": "base64",
                    "mode": mode,
                }));
            }
            ExportedChangeEntry::Delete { path } => deleted_paths.push(path.clone()),
        }
    }
    Ok(json!({
        "owner": owner,
        "repo": repo,
        "branch": pending.branch,
        "parent_sha": pending.parent_sha,
        "message": pending.message,
        "files": files,
        "deleted_paths": deleted_paths,
        "create_branch": pending.create_branch,
        "expected_tree_sha": pending.expected_tree_sha,
    }))
}

async fn require_room_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    let meta = ops::load_meta(host, room_id).await?;
    if !meta
        .repos
        .iter()
        .any(|entry| entry.repo.eq_ignore_ascii_case(repo))
    {
        return Err(HostError::new(
            "repo_not_authorized",
            format!("repository '{repo}' is not registered in this room"),
        ));
    }
    Ok(())
}

async fn load_binding<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    workspace_id: &str,
    repo: &str,
    branch: &str,
) -> Result<CheckoutBinding, HostError> {
    let key = binding_key(session_id, workspace_id, repo, branch)?;
    let Some(binding) = store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &key).await?
    else {
        return Err(HostError::new(
            "checkout_unbound",
            format!("no host checkout binding for '{repo}' branch '{branch}' in this workspace"),
        ));
    };
    if binding.workspace_id != workspace_id {
        return Err(HostError::new(
            "checkout_unbound",
            "host checkout binding workspace identity did not match live workspace",
        ));
    }
    Ok(binding)
}

fn verify_binding_matches_pending(
    binding: &CheckoutBinding,
    pending: &PendingPush,
) -> Result<(), HostError> {
    if binding.workspace_id != pending.workspace_id
        || binding.expected_base_tree_sha != pending.base_tree_sha
        || binding.github_parent_sha != pending.parent_sha
        || binding.repo_subpath != pending.repo_subpath
    {
        return Err(HostError::new(
            "stale_push",
            "checkout binding advanced or changed since push approval was requested",
        ));
    }
    Ok(())
}

fn validate_exported_entries(entries: &[ExportedChangeEntry]) -> Result<(), HostError> {
    if entries.len() > MAX_PUSH_ENTRIES {
        return Err(HostError::new(
            "too_many_files",
            format!("changeset has {} entries, exceeding cap of {MAX_PUSH_ENTRIES}", entries.len()),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;
    for entry in entries {
        let path = match entry {
            ExportedChangeEntry::File { path, .. } | ExportedChangeEntry::Delete { path } => path,
        };
        let _ = WorkspaceRelPath::parse(path)?;
        if path.split('/').any(|seg| seg == ".git") {
            return Err(HostError::new("invalid_path", "path must not target .git"));
        }
        if !seen.insert(path.as_str()) {
            return Err(HostError::new(
                "duplicate_path",
                format!("duplicate path '{path}' in exported changeset"),
            ));
        }
        if let ExportedChangeEntry::File {
            mode,
            bytes_base64,
            size_bytes,
            ..
        } = entry
        {
            validate_file_entry(mode, bytes_base64, *size_bytes, &mut total_bytes)?;
        }
    }
    Ok(())
}

fn validate_file_entry(
    mode: &str,
    bytes_base64: &str,
    size_bytes: usize,
    total_bytes: &mut usize,
) -> Result<(), HostError> {
    if !matches!(mode, "100644" | "100755" | "120000") {
        return Err(HostError::new(
            "invalid_export_payload",
            format!("unsupported git file mode '{mode}'"),
        ));
    }
    let decoded = STANDARD.decode(bytes_base64.as_bytes()).map_err(|_| {
        HostError::new("invalid_export_payload", "exported file payload is not valid base64")
    })?;
    if decoded.len() != size_bytes || decoded.len() > MAX_PUSH_FILE_BYTES {
        return Err(HostError::new(
            "file_too_large",
            "exported file size did not match declared size or exceeded cap",
        ));
    }
    *total_bytes = total_bytes.saturating_add(decoded.len());
    if *total_bytes > MAX_PUSH_TOTAL_BYTES {
        return Err(HostError::new(
            "batch_too_large",
            format!("exported changeset exceeds {MAX_PUSH_TOTAL_BYTES} byte cap"),
        ));
    }
    Ok(())
}

fn count_entries(entries: &[ExportedChangeEntry]) -> (usize, usize) {
    let mut files = 0usize;
    let mut deletes = 0usize;
    for entry in entries {
        match entry {
            ExportedChangeEntry::File { .. } => files += 1,
            ExportedChangeEntry::Delete { .. } => deletes += 1,
        }
    }
    (files, deletes)
}

fn summarize_paths(entries: &[ExportedChangeEntry]) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .take(MAX_CARD_PATHS)
        .map(|entry| match entry {
            ExportedChangeEntry::File { path, .. } => path.clone(),
            ExportedChangeEntry::Delete { path } => format!("- {path}"),
        })
        .collect();
    if entries.len() > MAX_CARD_PATHS {
        out.push(format!("... (+{} more)", entries.len() - MAX_CARD_PATHS));
    }
    out
}

fn resolve_commit_message(explicit: Option<&str>, subjects: &[String]) -> String {
    if let Some(msg) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return msg.to_owned();
    }
    let joined: Vec<&str> = subjects
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !joined.is_empty() {
        return joined.join("\n\n");
    }
    "Update workspace files".to_owned()
}

fn binding_key(
    session_id: &str,
    workspace_id: &str,
    repo: &str,
    branch: &str,
) -> Result<String, HostError> {
    serde_json::to_string(&(session_id, workspace_id, repo.to_ascii_lowercase(), branch))
        .map_err(|err| HostError::new("encode_error", err.to_string()))
}

fn validate_repo(repo: &str) -> Result<(), HostError> {
    if split_repo(repo).is_none() {
        return Err(HostError::new("invalid_argument", "repo must be owner/name"));
    }
    Ok(())
}

fn validate_branch(branch: &str) -> Result<(), HostError> {
    let invalid = branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("..")
        || branch.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || branch.split('/').any(|seg| seg.is_empty() || seg == ".");
    if invalid {
        return Err(HostError::new(
            "invalid_branch",
            format!("invalid branch '{branch}'"),
        ));
    }
    Ok(())
}

fn is_hex_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_hex_sha(sha: &str, field: &str) -> Result<(), HostError> {
    if !is_hex_sha(sha) {
        return Err(HostError::new(
            "invalid_argument",
            format!("{field} must be a 40-character lowercase hex SHA"),
        ));
    }
    Ok(())
}

fn is_pre_publish_error(code: &str) -> bool {
    matches!(
        code,
        "tree_mismatch"
            | "invalid_argument"
            | "invalid_branch"
            | "invalid_parent_sha"
            | "invalid_expected_tree_sha"
            | "invalid_message"
            | "empty_commit"
            | "too_many_files"
            | "invalid_path"
            | "duplicate_path"
            | "batch_too_large"
            | "file_too_large"
            | "invalid_base64"
            | "missing_tree_sha"
            | "missing_blob_sha"
            | "missing_commit_sha"
            | "not_configured"
            | "service_not_found"
    )
}

fn sandbox_required_error() -> HostError {
    HostError::new(
        "sandbox_required",
        "an active remote compute sandbox is required to push changes",
    )
}

fn compute_unavailable_error() -> HostError {
    HostError::new(
        "compute_unavailable",
        "the session's bound compute sandbox is not awake with a live identity",
    )
}

fn approval_unavailable_error() -> HostError {
    HostError::new(
        "approval_unavailable",
        "push requires the dyna.ops approval gate",
    )
}
