use std::fs::File;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::host::HostError;

pub const VIBE_VERSION: &str = "3.1.5";
pub const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
const RELEASE_BASE: &str = "https://github.com/mistralai/mistral-vibe/releases/download";

pub fn release_url(arch: &str) -> Result<String, HostError> {
    if !matches!(arch, "x86_64" | "aarch64") {
        return Err(HostError::new(
            "invalid_arch",
            format!("unsupported vibe-acp architecture '{arch}'"),
        ));
    }
    Ok(format!(
        "{RELEASE_BASE}/v{VIBE_VERSION}/vibe-acp-linux-{arch}-{VIBE_VERSION}.tar.gz"
    ))
}

pub fn validate_release_url(url: &str) -> Result<(), HostError> {
    let x64 = release_url("x86_64")?;
    let arm = release_url("aarch64")?;
    if url != x64 && url != arm {
        return Err(HostError::new(
            "invalid_download_url",
            "download URL does not match pinned Mistral Vibe 3.1.5 release tarball",
        ));
    }
    Ok(())
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), HostError> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_BINARY_BYTES {
        return Err(HostError::new(
            "invalid_binary_size",
            "archive size is empty or exceeds 512 MiB cap",
        ));
    }
    let expected = normalize_hex(expected_hex)?;
    let actual = hex_lower(&Sha256::digest(bytes));
    if actual != expected {
        return Err(HostError::new(
            "checksum_mismatch",
            "archive sha256 checksum mismatch",
        ));
    }
    Ok(())
}

pub fn verify_archive_file(path: &Path, expected_hex: &str) -> Result<(), HostError> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| HostError::new("binary_missing", err.to_string()))?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_BINARY_BYTES {
        return Err(HostError::new(
            "invalid_binary_size",
            "archive must be a regular file between 1 byte and 512 MiB",
        ));
    }
    let expected = normalize_hex(expected_hex)?;
    let mut file = File::open(path).map_err(|err| HostError::new("binary_open", err.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| HostError::new("binary_read", err.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex_lower(&hasher.finalize());
    if actual != expected {
        return Err(HostError::new(
            "checksum_mismatch",
            "archive sha256 checksum mismatch",
        ));
    }
    Ok(())
}

fn normalize_hex(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HostError::new(
            "invalid_checksum",
            "expected a 64-character sha256 hex digest",
        ));
    }
    Ok(trimmed)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
