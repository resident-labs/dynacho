use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use nacho_contracts::file_store::MAX_FILE_BYTES;
use crate::host::HostError;

pub(crate) fn validate_token(field: &str, value: &str) -> Result<(), HostError> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(HostError::new(
            "invalid_input",
            format!("{field} must match [A-Za-z0-9_-]+"),
        ));
    }
    Ok(())
}

pub(crate) fn generate_attachment_id() -> Result<String, HostError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| HostError::new("random_failed", format!("failed to generate id: {err}")))?;
    let mut id = String::with_capacity(36);
    id.push_str("att_");
    for byte in bytes {
        let _ = write!(&mut id, "{byte:02x}");
    }
    Ok(id)
}

pub(crate) fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | '\0'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || matches!(trimmed, "." | "..") {
        return "file".to_owned();
    }
    trimmed.to_owned()
}

pub(crate) fn validate_staged_name(name: &str) -> Result<(), HostError> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | '\0'))
    {
        return Err(HostError::new(
            "invalid_input",
            "staged_name must be a safe basename",
        ));
    }
    Ok(())
}

pub(crate) fn validate_rel_path(rel: &str) -> Result<PathBuf, HostError> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') || rel.starts_with('/') {
        return Err(HostError::new(
            "invalid_path",
            "relative shared path is invalid",
        ));
    }
    let path = Path::new(rel);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            _ => {
                return Err(HostError::new(
                    "invalid_path",
                    "relative shared path must not contain traversal segments",
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(HostError::new(
            "invalid_path",
            "relative shared path must not be empty",
        ));
    }
    Ok(normalized)
}

pub(crate) fn confine_regular_file(root: &Path, rel: &Path) -> Result<(PathBuf, u64), HostError> {
    let canon_root = fs::canonicalize(root)
        .map_err(|err| HostError::new("not_found", format!("root unavailable: {err}")))?;
    let candidate = root.join(rel);
    let sym_meta = fs::symlink_metadata(&candidate)
        .map_err(|err| HostError::new("not_found", format!("file unavailable: {err}")))?;
    if !sym_meta.file_type().is_file() {
        return Err(HostError::new(
            "invalid_path",
            "path must refer to a regular file",
        ));
    }
    let canon_file = fs::canonicalize(&candidate)
        .map_err(|err| HostError::new("not_found", format!("file unavailable: {err}")))?;
    if !canon_file.starts_with(&canon_root) {
        return Err(HostError::new(
            "invalid_path",
            "path escapes allowed root directory",
        ));
    }
    Ok((canon_file, sym_meta.len()))
}

pub(crate) fn write_bytes_to_shared(
    shared_root: &Path,
    id: &str,
    safe_name: &str,
    bytes: &[u8],
) -> Result<(String, u64), HostError> {
    let size = bytes.len() as u64;
    if size > MAX_FILE_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {MAX_FILE_BYTES} byte limit"),
        ));
    }
    let dest_dir = shared_root.join("attachments").join(id);
    fs::create_dir_all(&dest_dir)
        .map_err(|err| HostError::new("io_error", format!("failed to create dir: {err}")))?;
    let dest = dest_dir.join(safe_name);
    fs::write(&dest, bytes)
        .map_err(|err| HostError::new("io_error", format!("failed to write file: {err}")))?;
    let rel_path = format!("attachments/{id}/{safe_name}");
    let _ = confine_regular_file(shared_root, Path::new(&rel_path))?;
    Ok((rel_path, size))
}

pub(crate) fn move_staged_to_shared(
    staging_dir: &Path,
    staged_name: &str,
    shared_root: &Path,
    id: &str,
    safe_name: &str,
) -> Result<(String, u64), HostError> {
    validate_staged_name(staged_name)?;
    let (canon_src, size) = confine_regular_file(staging_dir, Path::new(staged_name))?;
    if size > MAX_FILE_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {MAX_FILE_BYTES} byte limit"),
        ));
    }
    let dest_dir = shared_root.join("attachments").join(id);
    fs::create_dir_all(&dest_dir)
        .map_err(|err| HostError::new("io_error", format!("failed to create dir: {err}")))?;
    let dest = dest_dir.join(safe_name);
    if fs::rename(&canon_src, &dest).is_err() {
        let copied = copy_bounded(&canon_src, &dest)?;
        let _ = fs::remove_file(&canon_src);
        let rel_path = format!("attachments/{id}/{safe_name}");
        let _ = confine_regular_file(shared_root, Path::new(&rel_path))?;
        return Ok((rel_path, copied));
    }
    let rel_path = format!("attachments/{id}/{safe_name}");
    let (_, final_size) = confine_regular_file(shared_root, Path::new(&rel_path))?;
    Ok((rel_path, final_size))
}

pub(crate) fn copy_host_file_to_shared(
    src: &Path,
    shared_root: &Path,
    id: &str,
    safe_name: &str,
) -> Result<(String, u64), HostError> {
    let sym_meta = fs::symlink_metadata(src)
        .map_err(|err| HostError::new("not_found", format!("source file unavailable: {err}")))?;
    if !sym_meta.file_type().is_file() {
        return Err(HostError::new(
            "invalid_path",
            "source path must be a regular file",
        ));
    }
    if sym_meta.len() > MAX_FILE_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {MAX_FILE_BYTES} byte limit"),
        ));
    }
    let dest_dir = shared_root.join("attachments").join(id);
    fs::create_dir_all(&dest_dir)
        .map_err(|err| HostError::new("io_error", format!("failed to create dir: {err}")))?;
    let dest = dest_dir.join(safe_name);
    let copied = match copy_bounded(src, &dest) {
        Ok(size) => size,
        Err(err) => {
            let _ = fs::remove_dir_all(&dest_dir);
            return Err(err);
        }
    };
    let rel_path = format!("attachments/{id}/{safe_name}");
    let _ = confine_regular_file(shared_root, Path::new(&rel_path))?;
    Ok((rel_path, copied))
}

fn copy_bounded(src: &Path, dest: &Path) -> Result<u64, HostError> {
    let file = File::open(src)
        .map_err(|err| HostError::new("io_error", format!("failed to open source: {err}")))?;
    let mut out = File::create(dest)
        .map_err(|err| HostError::new("io_error", format!("failed to create dest: {err}")))?;
    let mut limited = file.take(MAX_FILE_BYTES + 1);
    let copied = io::copy(&mut limited, &mut out)
        .map_err(|err| HostError::new("io_error", format!("failed to copy file: {err}")))?;
    out.flush()
        .map_err(|err| HostError::new("io_error", format!("failed to flush file: {err}")))?;
    if copied > MAX_FILE_BYTES {
        let _ = fs::remove_file(dest);
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {MAX_FILE_BYTES} byte limit"),
        ));
    }
    Ok(copied)
}

pub(crate) fn remove_owned_file(shared_root: &Path, id: &str, rel_path: &str) {
    let owned_prefix = format!("attachments/{id}/");
    if !rel_path.starts_with(&owned_prefix) {
        return;
    }
    let Ok(rel) = validate_rel_path(rel_path) else {
        return;
    };
    let Ok((canon_file, _)) = confine_regular_file(shared_root, &rel) else {
        return;
    };
    let _ = fs::remove_file(&canon_file);
    if let Some(parent) = canon_file.parent() {
        let _ = fs::remove_dir(parent);
    }
}

pub(crate) fn infer_mime_type(name: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    let mime = match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("md" | "markdown") => "text/markdown",
        Some("txt" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs") => "text/javascript",
        Some("ts" | "tsx") => "text/typescript",
        Some("rs") => "text/x-rust",
        Some("py") => "text/x-python",
        Some("toml") => "application/toml",
        Some("yaml" | "yml") => "application/yaml",
        Some("csv") => "text/csv",
        Some("xml") => "application/xml",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

pub(crate) fn read_regular_nofollow_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, HostError> {
    let limit = max_bytes.min(MAX_FILE_BYTES);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(map_open_error)?;
    let meta = file
        .metadata()
        .map_err(|err| HostError::new("io_error", format!("failed to stat file: {err}")))?;
    if !meta.is_file() {
        return Err(HostError::new(
            "invalid_path",
            "path must refer to a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| HostError::new("io_error", format!("failed to read file: {err}")))?;
    if bytes.len() as u64 > limit {
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {limit} byte limit"),
        ));
    }
    Ok(bytes)
}

fn map_open_error(err: io::Error) -> HostError {
    if err.kind() == ErrorKind::NotFound {
        return HostError::new("not_found", "file unavailable");
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ELOOP) {
        return HostError::new("invalid_path", "symlink is not allowed");
    }
    HostError::new("io_error", format!("failed to open file: {err}"))
}
