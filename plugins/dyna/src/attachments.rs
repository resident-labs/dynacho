use std::future::Future;
use std::pin::Pin;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_room::types::AttachmentRef;
use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::file_store::{DeleteFileReq, PutFileReq};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, call_void};
use crate::models::FeedEntry;

pub(crate) const MAX_PATHS_PER_POST: usize = 10;
pub(crate) const MAX_PATH_BYTES: usize = 4096;
pub(crate) const MAX_FILE_RAW_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_BATCH_RAW_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_BATCH_ENCODED_BYTES: usize = MAX_BATCH_RAW_BYTES.div_ceil(3) * 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeExportError {
    pub code: String,
    pub message: String,
}

impl ComputeExportError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<ComputeExportError> for HostError {
    fn from(err: ComputeExportError) -> Self {
        Self::new(err.code, err.message)
    }
}

pub type ExportFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ExportWorkspaceFileRes, ComputeExportError>> + Send + 'a>>;

pub type WorkspaceIdentityFuture<'a> =
    Pin<Box<dyn Future<Output = Result<WorkspaceIdentity, ComputeExportError>> + Send + 'a>>;

pub type ExportChangesFuture<'a> = Pin<
    Box<dyn Future<Output = Result<ExportWorkspaceChangesRes, ComputeExportError>> + Send + 'a>,
>;

pub type MarkPublishedFuture<'a> = Pin<
    Box<dyn Future<Output = Result<MarkWorkspacePublishedRes, ComputeExportError>> + Send + 'a>,
>;

pub trait ComputeExportTransfer: Send + Sync {
    fn export_workspace_file<'a>(&'a self, req: ExportWorkspaceFileReq) -> ExportFuture<'a>;

    fn resolve_workspace_identity<'a>(
        &'a self,
        req: WorkspaceIdentityReq,
    ) -> WorkspaceIdentityFuture<'a> {
        Box::pin(async move {
            Err(ComputeExportError::new(
                "unsupported_provider",
                format!(
                    "compute service '{}' does not support workspace identity lookup",
                    req.service
                ),
            ))
        })
    }

    fn export_workspace_changes<'a>(
        &'a self,
        req: ExportWorkspaceChangesReq,
    ) -> ExportChangesFuture<'a> {
        Box::pin(async move {
            Err(ComputeExportError::new(
                "unsupported_provider",
                format!(
                    "compute service '{}' does not support workspace changeset export",
                    req.service
                ),
            ))
        })
    }

    fn mark_workspace_published<'a>(
        &'a self,
        req: MarkWorkspacePublishedReq,
    ) -> MarkPublishedFuture<'a> {
        Box::pin(async move {
            Err(ComputeExportError::new(
                "unsupported_provider",
                format!(
                    "compute service '{}' does not support workspace publication checkpoints",
                    req.service
                ),
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIdentityReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIdentity {
    pub generation: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportWorkspaceChangesReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit_sha: Option<String>,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub max_entries: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportedChangeEntry {
    File {
        path: String,
        mode: String,
        bytes_base64: String,
        size_bytes: usize,
    },
    Delete {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportWorkspaceChangesRes {
    pub generation: String,
    pub workspace_id: String,
    pub base_tree_sha: String,
    pub snapshot_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commit_subjects: Vec<String>,
    pub entries: Vec<ExportedChangeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkWorkspacePublishedReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub snapshot_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkWorkspacePublishedRes {
    pub generation: String,
    pub workspace_id: String,
    pub published_tree_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceRelPath(String);

impl WorkspaceRelPath {
    pub(crate) fn parse(raw: &str) -> Result<Self, HostError> {
        if raw.trim().is_empty() {
            return Err(HostError::new("invalid_argument", "path cannot be empty"));
        }
        if raw.len() > MAX_PATH_BYTES {
            return Err(HostError::new("invalid_path", "path exceeds maximum length"));
        }
        if raw.starts_with('/') || raw.contains('\\') {
            return Err(HostError::new(
                "invalid_path",
                "path must be workspace-relative with '/' separators",
            ));
        }
        if raw.chars().any(char::is_control) {
            return Err(HostError::new(
                "invalid_path",
                "path must not contain control characters",
            ));
        }
        for segment in raw.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(HostError::new(
                    "invalid_path",
                    "path must contain only normal relative segments",
                ));
            }
        }
        Ok(Self(raw.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportWorkspaceFileReq {
    pub session_id: String,
    pub provider_id: String,
    pub service: String,
    pub path: String,
    pub max_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportWorkspaceFileRes {
    pub bytes_base64: String,
    pub size_bytes: usize,
    pub generation: String,
    pub workspace_id: String,
}

struct LiveExportSession<'a> {
    transfer: &'a dyn ComputeExportTransfer,
    session_id: String,
    provider_id: String,
    service: String,
    expected_generation: Option<String>,
    expected_workspace_id: Option<String>,
}

impl<'a> LiveExportSession<'a> {
    async fn resolve<H: Host + ?Sized>(
        transfer: Option<&'a dyn ComputeExportTransfer>,
        host: &H,
        session_id: &str,
    ) -> Result<Self, HostError> {
        let transfer = transfer.ok_or_else(|| {
            HostError::new(
                "compute_unavailable",
                "workspace file export is not configured on this host",
            )
        })?;
        let req = SessionComputeReq {
            session_id: session_id.to_owned(),
        };
        let binding: SessionComputeRes =
            call_json(host, services::COMPUTE, "get_session_compute", &req)
                .await
                .map_err(|_| sandbox_required_error())?;
        let pin = binding.pin.ok_or_else(sandbox_required_error)?;
        let provider_id = pin.provider_id.trim();
        let service = pin.service.trim();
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
        Ok(Self {
            transfer,
            session_id: session_id.to_owned(),
            provider_id: provider_id.to_owned(),
            service: service.to_owned(),
            expected_generation: None,
            expected_workspace_id: None,
        })
    }

    async fn export_file(
        &mut self,
        path: &WorkspaceRelPath,
        max_bytes: usize,
    ) -> Result<ExportWorkspaceFileRes, HostError> {
        let req = ExportWorkspaceFileReq {
            session_id: self.session_id.clone(),
            provider_id: self.provider_id.clone(),
            service: self.service.clone(),
            path: path.as_str().to_owned(),
            max_bytes,
            expected_generation: self.expected_generation.clone(),
            expected_workspace_id: self.expected_workspace_id.clone(),
        };
        let res = self.transfer.export_workspace_file(req).await?;
        let generation = res.generation.trim();
        let workspace_id = res.workspace_id.trim();
        if generation.is_empty() {
            return Err(HostError::new(
                "sandbox_generation_changed",
                "sandbox generation was missing while attaching files",
            ));
        }
        match self.expected_generation.as_deref() {
            Some(expected) if expected != generation => {
                return Err(HostError::new(
                    "sandbox_generation_changed",
                    "sandbox generation changed while attaching files",
                ));
            }
            None => self.expected_generation = Some(generation.to_owned()),
            Some(_) => {}
        }
        if workspace_id.is_empty() {
            return Err(HostError::new(
                "sandbox_generation_changed",
                "sandbox workspace identity was missing while attaching files",
            ));
        }
        match self.expected_workspace_id.as_deref() {
            Some(expected) if expected != workspace_id => {
                return Err(HostError::new(
                    "sandbox_generation_changed",
                    "sandbox workspace identity changed while attaching files",
                ));
            }
            None => self.expected_workspace_id = Some(workspace_id.to_owned()),
            Some(_) => {}
        }
        Ok(res)
    }
}

fn sandbox_required_error() -> HostError {
    HostError::new(
        "sandbox_required",
        "an active remote compute sandbox is required to attach files",
    )
}

fn compute_unavailable_error() -> HostError {
    HostError::new(
        "compute_unavailable",
        "the session's bound compute sandbox is not awake with a live identity",
    )
}

pub(crate) fn entry_attachments(entry: &FeedEntry) -> &[AttachmentRef] {
    if !entry.attachments.is_empty() {
        &entry.attachments
    } else {
        &entry.post.attachments
    }
}

pub(crate) fn validate_paths(paths: &[String]) -> Result<Vec<WorkspaceRelPath>, HostError> {
    if paths.len() > MAX_PATHS_PER_POST {
        return Err(HostError::new(
            "invalid_argument",
            format!("cannot attach more than {MAX_PATHS_PER_POST} files in one post"),
        ));
    }
    paths.iter().map(|raw| WorkspaceRelPath::parse(raw)).collect()
}

pub(crate) fn detect_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return "image/png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    "application/octet-stream"
}

pub(crate) async fn attach_paths<H: Host + ?Sized>(
    transfer: Option<&dyn ComputeExportTransfer>,
    host: &H,
    room_id: &str,
    session_id: &str,
    paths: &[String],
) -> Result<(Vec<AttachmentRef>, Vec<String>), HostError> {
    let validated = validate_paths(paths)?;
    let mut session = LiveExportSession::resolve(transfer, host, session_id).await?;
    let mut attached = Vec::with_capacity(validated.len());
    let mut created_ids = Vec::with_capacity(validated.len());
    let mut total_raw = 0usize;
    let mut total_encoded = 0usize;
    for path in &validated {
        let remaining_raw = MAX_FILE_RAW_BYTES.min(MAX_BATCH_RAW_BYTES.saturating_sub(total_raw));
        let remaining_encoded = MAX_BATCH_ENCODED_BYTES.saturating_sub(total_encoded);
        match export_and_store(
            &mut session,
            host,
            room_id,
            path,
            (remaining_raw, remaining_encoded),
        )
        .await
        {
            Ok((item, raw_len, encoded_len)) => {
                total_raw = total_raw.saturating_add(raw_len);
                total_encoded = total_encoded.saturating_add(encoded_len);
                created_ids.push(item.id.clone());
                attached.push(item);
            }
            Err(err) => {
                delete_attachments(host, &created_ids).await;
                return Err(err);
            }
        }
    }
    Ok((attached, created_ids))
}

async fn export_and_store<H: Host + ?Sized>(
    session: &mut LiveExportSession<'_>,
    host: &H,
    room_id: &str,
    path: &WorkspaceRelPath,
    budget: (usize, usize),
) -> Result<(AttachmentRef, usize, usize), HostError> {
    let (remaining_raw, remaining_encoded) = budget;
    let exported = session.export_file(path, remaining_raw).await?;
    let encoded_len = exported.bytes_base64.len();
    if encoded_len > remaining_encoded {
        return Err(HostError::new(
            "payload_too_large",
            "encoded attachment payload exceeds batch limit",
        ));
    }
    let decoded = STANDARD.decode(&exported.bytes_base64).map_err(|_| {
        HostError::new(
            "invalid_export_payload",
            "exported file payload is not valid base64",
        )
    })?;
    if decoded.len() > remaining_raw {
        return Err(HostError::new(
            "payload_too_large",
            "attachment exceeds maximum allowed size",
        ));
    }
    let req = PutFileReq {
        scope_id: room_id.to_owned(),
        name: path.file_name().to_owned(),
        mime_type: detect_mime_type(&decoded).to_owned(),
        bytes_base64: Some(exported.bytes_base64),
        staged_name: None,
    };
    let item: AttachmentRef = call_json(host, services::FILE_STORE, "put", &req).await?;
    Ok((item, decoded.len(), encoded_len))
}

pub(crate) async fn delete_attachments<H: Host + ?Sized>(host: &H, ids: &[String]) {
    for id in ids {
        let req = DeleteFileReq { id: id.clone() };
        let _ = call_void(host, services::FILE_STORE, "delete", &req).await;
    }
}
