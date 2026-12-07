use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_room::repo::split_repo;
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::attachments::{
    ComputeExportTransfer, ExportWorkspaceChangesReq, ExportWorkspaceChangesRes,
    ExportedChangeEntry, MarkWorkspacePublishedReq, WorkspaceIdentityReq, WorkspaceRelPath,
};
use crate::host::{Host, HostError, call_json, decode};
pub(crate) use crate::hydrate::NS_PUSH_INFLIGHT;
use crate::hydrate::{CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, push_binding_key};
use crate::store;

pub(crate) const NS_PUSH_SLOT: &str = "dyna_rooms_push_slot";
pub(crate) const NS_PUSH_BRANCH: &str = "dyna_rooms_push_branch";
pub(crate) const TOPIC_APPROVAL_STATUS: &str = "dyna.approval.status";
pub(crate) const PUSH_OP_KIND: &str = "github.push";
pub(crate) const SLOT_RESERVE_LEASE_MS: i64 = 120_000;
pub(crate) const MAX_PUSH_ENTRIES: usize = 200;
pub(crate) const MAX_PUSH_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_PUSH_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_CARD_PATHS: usize = 20;

pub(crate) struct ReadyBinding {
    pub binding: CheckoutBinding,
    pub github_parent_sha: String,
    pub expected_base_tree_sha: String,
    pub last_head_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BranchPushState {
    pub commit_sha: String,
    pub tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_head_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PushSlot {
    pub nonce: String,
    pub room_id: String,
    pub session_id: String,
    pub repo: String,
    pub branch: String,
    pub reserved_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlotOpStatus {
    Live(String),
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum InFlightState {
    InFlight,
    VerifiedReceipt { commit_sha: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PushInFlight {
    pub nonce: String,
    pub room_id: String,
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub workspace_id: String,
    pub generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub create_branch: bool,
    pub parent_sha: String,
    pub expected_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub files_committed: usize,
    pub files_deleted: usize,
    #[serde(flatten)]
    pub state: InFlightState,
}

pub(crate) fn push_slot_key(session_id: &str, repo: &str, branch: &str) -> String {
    format!("{session_id}:{}:{branch}", repo.to_ascii_lowercase())
}

pub(crate) fn push_branch_key(session_id: &str, repo: &str, branch: &str) -> String {
    push_slot_key(session_id, repo, branch)
}

pub(crate) fn is_allowed_push_branch(base: &str, branch: &str) -> bool {
    branch == base || branch.strip_prefix(base).is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
}

pub(crate) async fn clear_branch_states<H: Host + ?Sized>(
    host: &H,
    prefix: &str,
) -> Result<(), HostError> {
    let req = KvListReq {
        namespace: NS_PUSH_BRANCH.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    for entry in res.entries {
        store::del_kv(host, NS_PUSH_BRANCH, &entry.key).await?;
    }
    Ok(())
}

pub(crate) async fn sweep_session_branch_states<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let req = KvListReq {
        namespace: NS_PUSH_BRANCH.to_owned(),
        prefix: format!("{session_id}:"),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    for entry in res.entries {
        let has_inflight = store::get_kv::<_, Value>(host, NS_PUSH_INFLIGHT, &entry.key)
            .await?
            .is_some();
        if !has_inflight {
            store::del_kv(host, NS_PUSH_BRANCH, &entry.key).await?;
        }
    }
    Ok(())
}

pub(crate) async fn has_inflight_for_branch_or_legacy<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    repo: &str,
    branch: &str,
) -> Result<bool, HostError> {
    let branch_key = push_branch_key(session_id, repo, branch);
    if store::get_kv::<_, Value>(host, NS_PUSH_INFLIGHT, &branch_key)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    let legacy_key = push_binding_key(session_id, repo);
    Ok(store::get_kv::<_, Value>(host, NS_PUSH_INFLIGHT, &legacy_key)
        .await?
        .is_some())
}

pub(crate) async fn load_ready_binding_for_branch<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    repo: &str,
    branch: &str,
) -> Result<ReadyBinding, HostError> {
    let key = push_binding_key(session_id, repo);
    let Some(binding) = store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &key).await?
    else {
        return Err(HostError::new(
            "checkout_unbound",
            format!("no host checkout binding for '{repo}' in this session"),
        ));
    };
    let (github_parent_sha, expected_base_tree_sha, last_head_sha) = match &binding.state {
        CheckoutBindingState::Ready {
            github_parent_sha,
            expected_base_tree_sha,
            last_head_sha,
        } => (
            github_parent_sha.clone(),
            expected_base_tree_sha.clone(),
            last_head_sha.clone(),
        ),
        CheckoutBindingState::Hydrating { .. } => {
            return Err(HostError::new(
                "checkout_not_ready",
                format!("checkout for '{repo}' is still hydrating"),
            ));
        }
    };
    if binding.session_id != session_id {
        return Err(HostError::new(
            "checkout_unbound",
            format!(
                "host checkout binding for '{repo}' did not match session '{session_id}' (bound to '{}')",
                binding.session_id
            ),
        ));
    }
    if !is_allowed_push_branch(&binding.branch, branch) {
        return Err(HostError::new(
            "branch_not_allowed",
            format!(
                "branch '{branch}' is not allowed for this session (allowed: '{}' or '{}-*')",
                binding.branch, binding.branch
            ),
        ));
    }
    Ok(ReadyBinding {
        binding,
        github_parent_sha,
        expected_base_tree_sha,
        last_head_sha,
    })
}

pub(crate) fn verify_binding_workspace(
    ready: &ReadyBinding,
    workspace_id: &str,
) -> Result<(), HostError> {
    if ready.binding.workspace_id != workspace_id {
        return Err(HostError::new(
            "checkout_unbound",
            format!(
                "host checkout binding for '{}' did not match live workspace '{workspace_id}' (bound to '{}')",
                ready.binding.repo, ready.binding.workspace_id
            ),
        ));
    }
    Ok(())
}

pub(crate) async fn load_ready_binding<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    workspace_id: &str,
    repo: &str,
    branch: &str,
) -> Result<ReadyBinding, HostError> {
    let ready = load_ready_binding_for_branch(host, session_id, repo, branch).await?;
    verify_binding_workspace(&ready, workspace_id)?;
    Ok(ready)
}

pub(crate) async fn fetch_op_record<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    op_id: &str,
) -> Result<Option<Value>, HostError> {
    let req = json!({ "action": "get", "id": op_id, "room_id": room_id });
    let val = host.emit_intercept(TOPIC_APPROVAL_STATUS, req).await?;
    match val.get("found").and_then(Value::as_bool) {
        Some(false) => Ok(None),
        Some(true) => Ok(Some(val["operation"].clone())),
        None => Err(HostError::new(
            "ops_unavailable",
            "approval status get was not handled by dyna.ops",
        )),
    }
}

async fn inspect_known_op<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    op_id: &str,
) -> Result<SlotOpStatus, HostError> {
    let Some(op) = fetch_op_record(host, room_id, op_id).await? else {
        return Ok(SlotOpStatus::Terminal);
    };
    match op.get("state").and_then(Value::as_str) {
        Some("pending" | "approved" | "running") => Ok(SlotOpStatus::Live(op_id.to_owned())),
        Some("done" | "failed" | "denied" | "withdrawn" | "expired") => Ok(SlotOpStatus::Terminal),
        _ => Err(HostError::new(
            "ops_unavailable",
            "approval status get returned an unknown operation state",
        )),
    }
}

pub(crate) async fn reserve_slot_under_gate<H: Host + ?Sized>(
    host: &H,
    candidate: &mut PushSlot,
) -> Result<(), HostError> {
    let key = push_slot_key(&candidate.session_id, &candidate.repo, &candidate.branch);
    let now = host.now_ms();
    if let Some(existing) = store::get_kv::<_, PushSlot>(host, NS_PUSH_SLOT, &key).await? {
        if let Some(op_id) = existing.op_id.as_deref() {
            match inspect_known_op(host, &existing.room_id, op_id).await? {
                SlotOpStatus::Live(id) => {
                    return Err(HostError::new(
                        "push_pending",
                        format!(
                            "a push approval ({id}) is already pending for {}:{}",
                            candidate.repo, candidate.branch
                        ),
                    ));
                }
                SlotOpStatus::Terminal => {
                    store::del_kv(host, NS_PUSH_SLOT, &key).await?;
                }
            }
        } else if now.saturating_sub(existing.reserved_at_ms) < SLOT_RESERVE_LEASE_MS {
            return Err(HostError::new(
                "push_pending",
                format!(
                    "a push submission ({}) is already in progress for {}:{}",
                    existing.nonce, candidate.repo, candidate.branch
                ),
            ));
        }
    }
    candidate.reserved_at_ms = now;
    store::put_kv(host, NS_PUSH_SLOT, &key, candidate).await
}

pub(crate) async fn stamp_slot_op_under_gate<H: Host + ?Sized>(
    host: &H,
    slot: &PushSlot,
    op_id: &str,
) -> Result<bool, HostError> {
    let key = push_slot_key(&slot.session_id, &slot.repo, &slot.branch);
    let Some(mut current) = store::get_kv::<_, PushSlot>(host, NS_PUSH_SLOT, &key).await? else {
        return Ok(false);
    };
    if current.nonce != slot.nonce {
        return Ok(false);
    }
    current.op_id = Some(op_id.to_owned());
    store::put_kv(host, NS_PUSH_SLOT, &key, &current).await?;
    Ok(true)
}

pub(crate) async fn withdraw_displaced_op<H: Host + ?Sized>(
    host: &H,
    op_id: &str,
    session_id: &str,
) {
    let req = json!({
        "action": "withdraw",
        "id": op_id,
        "actor_session": session_id,
    });
    let _ = host.emit_intercept(TOPIC_APPROVAL_STATUS, req).await;
}

pub(crate) async fn release_slot_if_owner<H: Host + ?Sized>(host: &H, key: &str, nonce: &str) {
    let Ok(Some(current)) = store::get_kv::<_, PushSlot>(host, NS_PUSH_SLOT, key).await else {
        return;
    };
    if current.nonce == nonce {
        let _ = store::del_kv(host, NS_PUSH_SLOT, key).await;
    }
}

pub(crate) async fn list_slots<H: Host + ?Sized>(
    host: &H,
    prefix: &str,
) -> Result<Vec<(String, PushSlot)>, HostError> {
    let req = KvListReq {
        namespace: NS_PUSH_SLOT.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut out = Vec::new();
    for entry in res.entries {
        if let Ok(slot) = decode::<PushSlot>(entry.value) {
            out.push((entry.key, slot));
        }
    }
    Ok(out)
}

pub(crate) fn validate_repo(repo: &str) -> Result<(), HostError> {
    if split_repo(repo).is_none() {
        return Err(HostError::new("invalid_argument", "repo must be owner/name"));
    }
    Ok(())
}

pub(crate) fn validate_branch(branch: &str) -> Result<(), HostError> {
    let invalid = branch.is_empty()
        || branch == "@"
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        || branch
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg.starts_with('.') || seg.ends_with(".lock"));
    if invalid {
        return Err(HostError::new(
            "invalid_branch",
            format!("invalid branch '{branch}'"),
        ));
    }
    Ok(())
}

pub(crate) fn is_hex_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn validate_hex_sha(sha: &str, field: &str) -> Result<(), HostError> {
    if !is_hex_sha(sha) {
        return Err(HostError::new(
            "invalid_argument",
            format!("{field} must be a 40-character lowercase hex SHA"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_exported_entries(entries: &[ExportedChangeEntry]) -> Result<(), HostError> {
    if entries.len() > MAX_PUSH_ENTRIES {
        return Err(HostError::new(
            "too_many_files",
            format!(
                "changeset has {} entries, exceeding cap of {MAX_PUSH_ENTRIES}",
                entries.len()
            ),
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
        HostError::new(
            "invalid_export_payload",
            "exported file payload is not valid base64",
        )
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

pub(crate) fn count_entries(entries: &[ExportedChangeEntry]) -> (usize, usize) {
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

pub(crate) struct PushPathSummary {
    pub paths: Vec<String>,
    pub deleted: Vec<String>,
    pub omitted: usize,
}

fn cap_paths(all: Vec<String>) -> (Vec<String>, usize) {
    let omitted = all.len().saturating_sub(MAX_CARD_PATHS);
    let out: Vec<String> = all.into_iter().take(MAX_CARD_PATHS).collect();
    (out, omitted)
}

pub(crate) fn summarize_paths(entries: &[ExportedChangeEntry]) -> PushPathSummary {
    let mut paths = Vec::new();
    let mut deleted = Vec::new();
    for entry in entries {
        match entry {
            ExportedChangeEntry::File { path, .. } => paths.push(path.clone()),
            ExportedChangeEntry::Delete { path } => deleted.push(path.clone()),
        }
    }
    let (paths, omitted_paths) = cap_paths(paths);
    let (deleted, omitted_deleted) = cap_paths(deleted);
    PushPathSummary {
        paths,
        deleted,
        omitted: omitted_paths + omitted_deleted,
    }
}

pub(crate) fn resolve_commit_message(explicit: Option<&str>, subjects: &[String]) -> String {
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

pub(crate) fn denied_op_error(op: &Value) -> HostError {
    let reason = op
        .get("decision_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("push approval was denied");
    HostError::new("approval_denied", reason)
}

pub(crate) fn failed_op_error(op: &Value) -> HostError {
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
    HostError::new(code, msg)
}

pub(crate) fn sandbox_required_error() -> HostError {
    HostError::new(
        "sandbox_required",
        "an active remote compute sandbox is required to push changes",
    )
}

pub(crate) fn compute_unavailable_error() -> HostError {
    HostError::new(
        "compute_unavailable",
        "the session's bound compute sandbox is not awake with a live identity",
    )
}

pub(crate) fn approval_unavailable_error() -> HostError {
    HostError::new(
        "approval_unavailable",
        "push requires the dyna.ops approval gate",
    )
}

pub(crate) fn is_pre_publish_error(code: &str) -> bool {
    code == "pre_publish_failed"
}

pub(crate) struct LiveComputeSession<'a> {
    pub transfer: &'a dyn ComputeExportTransfer,
    pub provider_id: String,
    pub service: String,
    pub generation: String,
    pub workspace_id: String,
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

pub(crate) async fn resolve_live_compute<'a, H: Host + ?Sized>(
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

pub(crate) async fn export_changes(
    live: &LiveComputeSession<'_>,
    session_id: &str,
    repo_subpath: &str,
    base_tree_sha: &str,
    last_head_sha: Option<&str>,
) -> Result<ExportWorkspaceChangesRes, HostError> {
    let req = ExportWorkspaceChangesReq {
        session_id: session_id.to_owned(),
        provider_id: live.provider_id.clone(),
        service: live.service.clone(),
        repo_subpath: Some(repo_subpath.to_owned()),
        base_tree_sha: base_tree_sha.to_owned(),
        base_commit_sha: last_head_sha.map(str::to_owned),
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
    if res.base_tree_sha != base_tree_sha {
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

pub(crate) async fn mark_published_best_effort(
    state: &RoomsState,
    session_id: &str,
    inflight: &PushInFlight,
) -> Option<String> {
    let Some(transfer) = state.compute_export.as_deref() else {
        return Some("compute export adapter unavailable for mark_workspace_published".to_owned());
    };
    let req = MarkWorkspacePublishedReq {
        session_id: session_id.to_owned(),
        provider_id: inflight.provider_id.clone(),
        service: inflight.service.clone(),
        repo_subpath: inflight.repo_subpath.clone(),
        branch: Some(inflight.branch.clone()),
        snapshot_tree_sha: inflight.expected_tree_sha.clone(),
        expected_generation: inflight.generation.clone(),
        expected_workspace_id: inflight.workspace_id.clone(),
    };
    match transfer.mark_workspace_published(req).await {
        Ok(_) => None,
        Err(err) => Some(format!(
            "mark_workspace_published failed ({}): {}",
            err.code, err.message
        )),
    }
}
