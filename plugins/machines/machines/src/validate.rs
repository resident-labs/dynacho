use dyna_machines_contracts::{EnrollMachineReq, MachineState, SshProfile};
use nacho_kernel::KernelError;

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
    let known_hosts_file = validate_abs_path("known_hosts_file", &profile.known_hosts_file)?;
    let host_key_fingerprint = validate_fingerprint(&profile.host_key_fingerprint)?;
    Ok(SshProfile {
        destination,
        port: profile.port,
        user,
        identity_file,
        known_hosts_file,
        host_key_fingerprint,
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

fn validate_fingerprint(raw: &str) -> Result<String, KernelError> {
    let value = raw.trim();
    if !value.starts_with("SHA256:") || value.len() <= "SHA256:".len() {
        return Err(invalid("host_key_fingerprint must start with 'SHA256:'"));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid(
            "host_key_fingerprint must not contain whitespace or control characters",
        ));
    }
    Ok(value.to_owned())
}

fn invalid(message: &str) -> KernelError {
    KernelError::plugin("invalid_args", message)
}
