use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use dyna_machines_contracts::{EnrollMachineReq, ExpectedPeer, MachineState, SshProfile};
use nacho_kernel::KernelError;
use sha2::{Digest, Sha256};

pub(crate) const MAX_EXEC_COMMAND_BYTES: usize = 16_384;

pub(crate) struct ValidatedEnrollment {
    pub slug: String,
    pub label: String,
    pub state: MachineState,
    pub exec_ssh: SshProfile,
}

pub(crate) fn validate_enrollment(req: EnrollMachineReq) -> Result<ValidatedEnrollment, KernelError> {
    let slug = validate_slug(&req.slug)?;
    let label = validate_label(&req.label)?;
    let exec_ssh = validate_ssh_profile(req.exec_ssh)?;
    Ok(ValidatedEnrollment {
        slug,
        label,
        state: req.state.unwrap_or(MachineState::Active),
        exec_ssh,
    })
}

pub(crate) fn validate_enrollment_id(raw: &str) -> Result<String, KernelError> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("invalid enrollment_id"));
    }
    Ok(id.to_owned())
}

pub(crate) fn new_enrollment_id() -> Result<String, KernelError> {
    let mut bytes = [0_u8; 12];
    getrandom::fill(&mut bytes)
        .map_err(|err| KernelError::plugin("rng_error", format!("failed to generate id: {err}")))?;
    let mut id = String::with_capacity(4 + bytes.len() * 2);
    id.push_str("mch_");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut id, "{byte:02x}");
    }
    Ok(id)
}

fn validate_slug(raw: &str) -> Result<String, KernelError> {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 64 {
        return Err(invalid("slug must be 1..=64 ASCII [a-z0-9_-] characters"));
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("slug must contain only lowercase ASCII letters, digits, '_' or '-'"));
    }
    Ok(slug.to_owned())
}

fn validate_label(raw: &str) -> Result<String, KernelError> {
    let label = raw.trim();
    let count = label.chars().count();
    if count == 0 || count > 120 {
        return Err(invalid("label must be 1..=120 characters"));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid("label must not contain control characters"));
    }
    Ok(label.to_owned())
}

fn validate_ssh_profile(profile: SshProfile) -> Result<SshProfile, KernelError> {
    let destination = validate_ssh_token("destination", &profile.destination)?;
    let user = validate_ssh_token("user", &profile.user)?;
    if profile.port == 0 {
        return Err(invalid("port must be between 1 and 65535"));
    }
    let identity_file = validate_abs_path("identity_file", &profile.identity_file)?;
    let host_key = validate_host_key(&profile.host_key)?;
    Ok(SshProfile {
        destination,
        port: profile.port,
        user,
        identity_file,
        host_key,
    })
}

fn validate_ssh_token(field: &str, raw: &str) -> Result<String, KernelError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(invalid(&format!("{field} is required")));
    }
    if value.starts_with('-') {
        return Err(invalid(&format!("{field} must not start with '-'")));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid(&format!("{field} must not contain whitespace or control characters")));
    }
    Ok(value.to_owned())
}

fn validate_abs_path(field: &str, raw: &str) -> Result<String, KernelError> {
    let value = raw.trim();
    if !value.starts_with('/') {
        return Err(invalid(&format!("{field} must be an absolute path")));
    }
    if value.chars().any(char::is_control) {
        return Err(invalid(&format!("{field} must not contain control characters")));
    }
    Ok(value.to_owned())
}

fn validate_host_key(raw: &str) -> Result<String, KernelError> {
    if raw.chars().any(|c| c == '\n' || c == '\r' || c.is_control()) {
        return Err(invalid("host_key must not contain newlines or control characters"));
    }
    let mut parts = raw.trim().split_ascii_whitespace();
    let Some(key_type) = parts.next() else {
        return Err(invalid("host_key is required"));
    };
    let Some(key_blob) = parts.next() else {
        return Err(invalid("host_key must include key type and base64 key blob"));
    };
    let valid_type = key_type.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && key_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'@' | b'.'));
    if !valid_type {
        return Err(invalid("host_key has an invalid key type"));
    }
    let decoded = STANDARD
        .decode(key_blob)
        .map_err(|_| invalid("host_key blob must be valid base64"))?;
    if decoded.is_empty() {
        return Err(invalid("host_key blob must not be empty"));
    }
    Ok(format!("{key_type} {key_blob}"))
}

pub(crate) fn host_key_fingerprint(host_key: &str) -> String {
    let Some(blob) = host_key.split_ascii_whitespace().nth(1) else {
        return "SHA256:unknown".to_owned();
    };
    let Ok(decoded) = STANDARD.decode(blob) else {
        return "SHA256:unknown".to_owned();
    };
    let digest = Sha256::digest(decoded);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

pub(crate) fn validate_exec_command(raw: &str) -> Result<String, KernelError> {
    if raw.trim().is_empty() {
        return Err(invalid("command is required"));
    }
    if raw.len() > MAX_EXEC_COMMAND_BYTES {
        return Err(invalid("command exceeds 16384 bytes"));
    }
    if raw.contains('\0') {
        return Err(invalid("command must not contain NUL bytes"));
    }
    Ok(raw.to_owned())
}

pub(crate) fn validate_exec_cwd(raw: Option<String>) -> Result<Option<String>, KernelError> {
    let Some(dir) = raw else {
        return Ok(None);
    };
    if dir.trim().is_empty() {
        return Err(invalid("cwd must not be empty when set"));
    }
    if dir.chars().any(char::is_control) {
        return Err(invalid("cwd must not contain control characters"));
    }
    Ok(Some(dir))
}

pub(crate) fn peer_matches(expected: &ExpectedPeer, profile: &SshProfile) -> bool {
    expected.destination == profile.destination
        && expected.port == profile.port
        && expected.user == profile.user
        && expected.host_key == profile.host_key
}

fn invalid(message: &str) -> KernelError {
    KernelError::plugin("invalid_args", message)
}
