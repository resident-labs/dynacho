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

pub const METHOD_EXPORT_WORKSPACE_FILE: &str = "export_workspace_file";

pub(crate) const MAX_PATHS_PER_POST: usize = 10;
pub(crate) const MAX_PATH_BYTES: usize = 4096;
pub(crate) const MAX_FILE_RAW_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_BATCH_RAW_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_BATCH_ENCODED_BYTES: usize = MAX_BATCH_RAW_BYTES.div_ceil(3) * 4;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

pub(crate) struct ComputeExportClient {
    service: String,
    session_id: String,
    expected_generation: Option<String>,
    expected_workspace_id: Option<String>,
}

impl ComputeExportClient {
    async fn resolve<H: Host + ?Sized>(host: &H, session_id: &str) -> Result<Self, HostError> {
        let req = SessionComputeReq {
            session_id: session_id.to_owned(),
        };
        let binding: SessionComputeRes =
            call_json(host, services::COMPUTE, "get_session_compute", &req)
                .await
                .map_err(|_| sandbox_required_error())?;
        let pin = binding.pin.ok_or_else(sandbox_required_error)?;
        let provider = pin.provider_id.trim();
        let service = pin.service.trim();
        if provider.is_empty()
            || provider.eq_ignore_ascii_case("local")
            || provider.eq_ignore_ascii_case("host_fallback")
            || service.is_empty()
        {
            return Err(sandbox_required_error());
        }
        let status_req = ComputeSessionReq {
            session_id: session_id.to_owned(),
        };
        let status: ComputeStatus = call_json(host, services::COMPUTE, "status", &status_req)
            .await
            .map_err(|_| compute_unavailable_error())?;
        if status.state == ComputeState::None {
            return Err(compute_unavailable_error());
        }
        Ok(Self {
            service: service.to_owned(),
            session_id: session_id.to_owned(),
            expected_generation: pin
                .generation
                .map(|g| g.trim().to_owned())
                .filter(|g| !g.is_empty()),
            expected_workspace_id: None,
        })
    }

    async fn export_file<H: Host + ?Sized>(
        &mut self,
        host: &H,
        path: &WorkspaceRelPath,
        max_bytes: usize,
    ) -> Result<ExportWorkspaceFileRes, HostError> {
        let req = ExportWorkspaceFileReq {
            session_id: self.session_id.clone(),
            path: path.as_str().to_owned(),
            max_bytes,
            expected_generation: self.expected_generation.clone(),
            expected_workspace_id: self.expected_workspace_id.clone(),
        };
        let res: ExportWorkspaceFileRes =
            call_json(host, &self.service, METHOD_EXPORT_WORKSPACE_FILE, &req).await?;
        reconcile_identity(
            &mut self.expected_generation,
            res.generation.as_deref(),
            "sandbox_generation_changed",
            "sandbox generation changed while attaching files",
        )?;
        reconcile_identity(
            &mut self.expected_workspace_id,
            res.workspace_id.as_deref(),
            "sandbox_generation_changed",
            "sandbox workspace changed while attaching files",
        )?;
        Ok(res)
    }
}

fn reconcile_identity(
    expected: &mut Option<String>,
    actual: Option<&str>,
    code: &str,
    message: &str,
) -> Result<(), HostError> {
    let actual = actual.map(str::trim).filter(|s| !s.is_empty());
    match (expected.as_deref(), actual) {
        (Some(exp), Some(act)) if exp != act => Err(HostError::new(code, message)),
        (None, Some(act)) => {
            *expected = Some(act.to_owned());
            Ok(())
        }
        _ => Ok(()),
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
        "the session's bound compute sandbox is not active",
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
    host: &H,
    room_id: &str,
    session_id: &str,
    paths: &[String],
) -> Result<(Vec<AttachmentRef>, Vec<String>), HostError> {
    let validated = validate_paths(paths)?;
    let mut client = ComputeExportClient::resolve(host, session_id).await?;
    let mut attached = Vec::with_capacity(validated.len());
    let mut created_ids = Vec::with_capacity(validated.len());
    let mut total_raw = 0usize;
    let mut total_encoded = 0usize;
    for path in &validated {
        let remaining_raw = MAX_FILE_RAW_BYTES.min(MAX_BATCH_RAW_BYTES.saturating_sub(total_raw));
        let remaining_encoded = MAX_BATCH_ENCODED_BYTES.saturating_sub(total_encoded);
        match export_and_store(
            &mut client,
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
    client: &mut ComputeExportClient,
    host: &H,
    room_id: &str,
    path: &WorkspaceRelPath,
    budget: (usize, usize),
) -> Result<(AttachmentRef, usize, usize), HostError> {
    let (remaining_raw, remaining_encoded) = budget;
    let exported = client.export_file(host, path, remaining_raw).await?;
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
