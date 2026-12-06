use dyna_room::repo::split_repo;
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::attachments::{ExportedChangeEntry, WorkspaceRelPath};
use crate::host::{Host, HostError, call_json, decode};
use crate::store;

pub(crate) const NS_PUSH_BINDING: &str = "dyna_rooms_push_binding";
pub(crate) const NS_PUSH_PENDING: &str = "dyna_rooms_push_pending";
pub(crate) const NS_PUSH_PENDING_META: &str = "dyna_rooms_push_pending_meta";
pub(crate) const NS_PUSH_INFLIGHT: &str = "dyna_rooms_push_inflight";
pub(crate) const DEFAULT_PENDING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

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
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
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

pub(crate) fn binding_key(
    session_id: &str,
    workspace_id: &str,
    repo: &str,
    branch: &str,
) -> Result<String, HostError> {
    serde_json::to_string(&(session_id, workspace_id, repo.to_ascii_lowercase(), branch))
        .map_err(|err| HostError::new("encode_error", err.to_string()))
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

pub(crate) async fn load_binding<H: Host + ?Sized>(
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

pub(crate) async fn put_pending<H: Host + ?Sized>(
    host: &H,
    pending: &PendingPush,
    op_id: Option<String>,
) -> Result<(), HostError> {
    store::put_kv(host, NS_PUSH_PENDING, &pending.pending_id, pending).await?;
    let meta = PendingPushMeta {
        pending_id: pending.pending_id.clone(),
        session_id: pending.session_id.clone(),
        expires_at_ms: pending.expires_at_ms,
        op_id,
    };
    store::put_kv(host, NS_PUSH_PENDING_META, &pending.pending_id, &meta).await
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
        expires_at_ms,
        op_id,
    };
    let _ = store::put_kv(host, NS_PUSH_PENDING_META, &pending.pending_id, &meta).await;
}

pub(crate) async fn delete_pending<H: Host + ?Sized>(host: &H, pending_id: &str) {
    let _ = store::del_kv(host, NS_PUSH_PENDING, pending_id).await;
    let _ = store::del_kv(host, NS_PUSH_PENDING_META, pending_id).await;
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

pub(crate) fn validate_hex_sha(sha: &str, field: &str) -> Result<(), HostError> {
    if !is_hex_sha(sha) {
        return Err(HostError::new(
            "invalid_argument",
            format!("{field} must be a 40-character lowercase hex SHA"),
        ));
    }
    Ok(())
}
