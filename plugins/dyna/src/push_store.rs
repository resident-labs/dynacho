use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_room::repo::split_repo;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::attachments::{ExportedChangeEntry, WorkspaceRelPath};
use crate::host::{Host, HostError, call_json, decode};
use crate::hydrate::{CheckoutBinding, CheckoutBindingState, NS_PUSH_BINDING, push_binding_key};
use crate::store;

pub(crate) const NS_PUSH_PENDING: &str = "dyna_rooms_push_pending";
pub(crate) const NS_PUSH_PENDING_META: &str = "dyna_rooms_push_pending_meta";
pub(crate) const NS_PUSH_INFLIGHT: &str = "dyna_rooms_push_inflight";
pub(crate) const DEFAULT_PENDING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

pub(crate) struct ReadyBinding {
    pub binding: CheckoutBinding,
    pub github_parent_sha: String,
    pub expected_base_tree_sha: String,
    pub last_head_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingPush {
    pub pending_id: String,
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
    pub create_branch: bool,
    pub message: String,
    pub parent_sha: String,
    pub expected_tree_sha: String,
    pub base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub expires_at_ms: i64,
    pub entries: Vec<ExportedChangeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingPushMeta {
    pub pending_id: String,
    pub session_id: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub branch: String,
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingStoreOutcome {
    Created,
    ReusedExisting { op_id: String },
    ConflictExisting { existing_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum InFlightState {
    InFlight,
    VerifiedReceipt { commit_sha: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PushInFlight {
    pub pending_id: String,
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

#[derive(Serialize)]
struct PendingHashInput<'a> {
    room_id: &'a str,
    session_id: &'a str,
    workspace_id: &'a str,
    repo_subpath: Option<&'a str>,
    repo: String,
    branch: &'a str,
    create_branch: bool,
    message: &'a str,
    parent_sha: &'a str,
    expected_tree_sha: &'a str,
    base_tree_sha: &'a str,
    head_sha: Option<&'a str>,
    entries: &'a [ExportedChangeEntry],
}

pub(crate) fn compute_pending_id(pending: &PendingPush) -> Result<String, HostError> {
    let input = PendingHashInput {
        room_id: &pending.room_id,
        session_id: &pending.session_id,
        workspace_id: &pending.workspace_id,
        repo_subpath: pending.repo_subpath.as_deref(),
        repo: pending.repo.to_ascii_lowercase(),
        branch: &pending.branch,
        create_branch: pending.create_branch,
        message: &pending.message,
        parent_sha: &pending.parent_sha,
        expected_tree_sha: &pending.expected_tree_sha,
        base_tree_sha: &pending.base_tree_sha,
        head_sha: pending.head_sha.as_deref(),
        entries: &pending.entries,
    };
    let bytes =
        serde_json::to_vec(&input).map_err(|err| HostError::new("encode_error", err.to_string()))?;
    let digest = Sha256::digest(&bytes);
    Ok(format!("push_{}", hex_encode(&digest)))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) async fn load_ready_binding<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    workspace_id: &str,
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
    if binding.session_id != session_id
        || binding.workspace_id != workspace_id
        || binding.branch != branch
    {
        return Err(HostError::new(
            "checkout_unbound",
            format!(
                "host checkout binding for '{repo}' did not match live workspace or branch '{branch}'"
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

pub(crate) async fn load_binding_for_reconcile<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    repo: &str,
    branch: &str,
) -> Result<CheckoutBinding, HostError> {
    let key = push_binding_key(session_id, repo);
    let Some(binding) = store::get_kv::<_, CheckoutBinding>(host, NS_PUSH_BINDING, &key).await?
    else {
        return Err(HostError::new(
            "checkout_unbound",
            format!("no host checkout binding for '{repo}' in this session"),
        ));
    };
    if matches!(binding.state, CheckoutBindingState::Hydrating { .. }) {
        return Err(HostError::new(
            "checkout_not_ready",
            format!("checkout for '{repo}' is still hydrating"),
        ));
    }
    if binding.session_id != session_id || binding.branch != branch {
        return Err(HostError::new(
            "checkout_unbound",
            format!("host checkout binding for '{repo}' did not match branch '{branch}'"),
        ));
    }
    Ok(binding)
}

pub(crate) async fn ensure_pending_stored<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
) -> Result<PendingStoreOutcome, HostError> {
    let now = host.now_ms();
    for meta in list_pending_meta(host).await {
        if now >= meta.expires_at_ms
            || meta.session_id != pending.session_id
            || !meta.repo.eq_ignore_ascii_case(&pending.repo)
            || meta.branch != pending.branch
        {
            continue;
        }
        let payload: Option<PendingPush> =
            store::get_kv(host, NS_PUSH_PENDING, &meta.pending_id).await?;
        if payload.is_none() {
            continue;
        }
        if meta.pending_id == pending.pending_id
            && let Some(op_id) = meta.op_id
        {
            return Ok(PendingStoreOutcome::ReusedExisting { op_id });
        }
        let existing_id = meta.op_id.unwrap_or(meta.pending_id);
        return Ok(PendingStoreOutcome::ConflictExisting { existing_id });
    }
    put_pending(host, pending, None).await?;
    Ok(PendingStoreOutcome::Created)
}

pub(crate) async fn put_pending<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    op_id: Option<String>,
) -> Result<(), HostError> {
    let meta = PendingPushMeta {
        pending_id: pending.pending_id.clone(),
        session_id: pending.session_id.clone(),
        repo: pending.repo.to_ascii_lowercase(),
        branch: pending.branch.clone(),
        expires_at_ms: pending.expires_at_ms,
        op_id,
    };
    store::put_kv(host, NS_PUSH_PENDING_META, &pending.pending_id, &meta).await?;
    store::put_kv(host, NS_PUSH_PENDING, &pending.pending_id, pending).await
}

pub(crate) async fn update_pending_meta<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    op_id: Option<String>,
    expires_at_ms: i64,
) {
    let meta = PendingPushMeta {
        pending_id: pending.pending_id.clone(),
        session_id: pending.session_id.clone(),
        repo: pending.repo.to_ascii_lowercase(),
        branch: pending.branch.clone(),
        expires_at_ms,
        op_id,
    };
    let _ = store::put_kv(host, NS_PUSH_PENDING_META, &pending.pending_id, &meta).await;
}

pub(crate) async fn delete_pending<H: Host + ?Sized>(host: &H, pending_id: &str) {
    if store::del_kv(host, NS_PUSH_PENDING, pending_id).await.is_ok() {
        let _ = store::del_kv(host, NS_PUSH_PENDING_META, pending_id).await;
    }
}

pub(crate) async fn sweep_expired_pending<H: Host + ?Sized>(host: &H) {
    let now = host.now_ms();
    for meta in list_pending_meta(host).await {
        if now >= meta.expires_at_ms {
            delete_pending(host, &meta.pending_id).await;
        }
    }
}

pub(crate) async fn cleanup_session_pending<H: Host + ?Sized>(
    host: &H,
    session_ids: &[String],
) {
    if session_ids.is_empty() {
        return;
    }
    for meta in list_pending_meta(host).await {
        if session_ids.iter().any(|sid| sid == &meta.session_id) {
            delete_pending(host, &meta.pending_id).await;
        }
    }
}

pub(crate) async fn cleanup_op_pending<H: Host + ?Sized>(host: &H, op_id: &str) {
    for meta in list_pending_meta(host).await {
        if meta.op_id.as_deref() == Some(op_id) {
            delete_pending(host, &meta.pending_id).await;
        }
    }
}

async fn list_pending_meta<H: Host + ?Sized>(host: &H) -> Vec<PendingPushMeta> {
    let req = KvListReq {
        namespace: NS_PUSH_PENDING_META.to_owned(),
        prefix: String::new(),
    };
    let Ok(res) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &req).await
    else {
        return Vec::new();
    };
    res.entries
        .into_iter()
        .filter_map(|entry| decode::<PendingPushMeta>(entry.value).ok())
        .collect()
}

pub(crate) fn validate_repo(repo: &str) -> Result<(), HostError> {
    if split_repo(repo).is_none() {
        return Err(HostError::new("invalid_argument", "repo must be owner/name"));
    }
    Ok(())
}

pub(crate) fn validate_branch(branch: &str) -> Result<(), HostError> {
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

pub(crate) fn is_hex_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) const MAX_PUSH_ENTRIES: usize = 200;
pub(crate) const MAX_PUSH_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_PUSH_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_CARD_PATHS: usize = 20;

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

pub(crate) fn summarize_paths(entries: &[ExportedChangeEntry]) -> Vec<String> {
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

pub(crate) fn is_pre_publish_error(code: &str) -> bool {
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
            | "github_unconfigured"
            | "service_not_found"
    )
}
