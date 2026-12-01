use std::fs::File;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha512};

use crate::host::HostError;

pub const AGY_VERSION: &str = "1.5.18";
pub const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
const MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const DOWNLOAD_PREFIX: &str =
    "https://storage.googleapis.com/antigravity-public/antigravity-cli/";

pub fn manifest_url(target: &str) -> Result<String, HostError> {
    let valid = !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !valid {
        return Err(HostError::new(
            "invalid_target",
            format!("invalid agy manifest target '{target}'"),
        ));
    }
    Ok(format!("{MANIFEST_BASE}/{target}.json"))
}

pub fn validate_download_url(url: &str) -> Result<(), HostError> {
    if !url.starts_with(DOWNLOAD_PREFIX)
        || url.len() <= DOWNLOAD_PREFIX.len()
        || url.contains("..")
        || url.contains('?')
        || url.contains('#')
        || url.contains('@')
        || url.chars().any(char::is_whitespace)
    {
        return Err(HostError::new(
            "invalid_download_url",
            "download URL is not under the official Antigravity GCS prefix",
        ));
    }
    Ok(())
}

pub fn verify_sha512(bytes: &[u8], expected_hex: &str) -> Result<(), HostError> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_BINARY_BYTES {
        return Err(HostError::new(
            "invalid_binary_size",
            "binary size is empty or exceeds 512 MiB cap",
        ));
    }
    let expected = normalize_hex(expected_hex)?;
    let actual = hex_lower(&Sha512::digest(bytes));
    if actual != expected {
        return Err(HostError::new(
            "checksum_mismatch",
            "binary sha512 checksum mismatch",
        ));
    }
    Ok(())
}

pub fn verify_binary_file(path: &Path, expected_hex: &str) -> Result<(), HostError> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| HostError::new("binary_missing", err.to_string()))?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_BINARY_BYTES {
        return Err(HostError::new(
            "invalid_binary_size",
            "binary file must be a regular file between 1 byte and 512 MiB",
        ));
    }
    let expected = normalize_hex(expected_hex)?;
    let mut file = File::open(path).map_err(|err| HostError::new("binary_open", err.to_string()))?;
    let mut hasher = Sha512::new();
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
            "binary sha512 checksum mismatch",
        ));
    }
    Ok(())
}

fn normalize_hex(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 128 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HostError::new(
            "invalid_checksum",
            "expected a 128-character sha512 hex digest",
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
