use sha2::{Digest, Sha256};
use thiserror::Error;

pub const MAX_COMMAND_PREFIX_BYTES: usize = 1 << 20;
const MAX_PKT_LEN: usize = 65520;
const SIDEBAND_CHUNK: usize = 65515;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReceivePackError {
    #[error("truncated pkt-line")]
    Truncated,
    #[error("invalid pkt-line header")]
    BadHeader,
    #[error("command section exceeds 1 MiB limit")]
    TooLarge,
    #[error("invalid receive-pack command")]
    BadCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivePackCommands {
    pub refs: Vec<String>,
    pub sideband: bool,
    pub consumed: usize,
}

pub fn parse_receive_pack_commands(input: &[u8]) -> Result<ReceivePackCommands, ReceivePackError> {
    let mut pos = 0usize;
    let mut refs = Vec::new();
    let mut sideband = false;
    loop {
        if input.len().saturating_sub(pos) < 4 {
            return Err(ReceivePackError::Truncated);
        }
        let len = parse_pkt_len(&input[pos..pos + 4])?;
        if pos.saturating_add(len) > MAX_COMMAND_PREFIX_BYTES {
            return Err(ReceivePackError::TooLarge);
        }
        pos += 4;
        if len == 0 {
            return Ok(ReceivePackCommands {
                refs,
                sideband,
                consumed: pos,
            });
        }
        let body_len = len - 4;
        if input.len().saturating_sub(pos) < body_len {
            return Err(ReceivePackError::Truncated);
        }
        let line = &input[pos..pos + body_len];
        pos += body_len;
        parse_command_line(line, &mut refs, &mut sideband)?;
    }
}

fn parse_pkt_len(hdr: &[u8]) -> Result<usize, ReceivePackError> {
    let text = std::str::from_utf8(hdr).map_err(|_| ReceivePackError::BadHeader)?;
    let len = usize::from_str_radix(text, 16).map_err(|_| ReceivePackError::BadHeader)?;
    if len > MAX_PKT_LEN || (len != 0 && len < 4) {
        return Err(ReceivePackError::BadHeader);
    }
    Ok(len)
}

fn parse_command_line(
    line: &[u8],
    refs: &mut Vec<String>,
    sideband: &mut bool,
) -> Result<(), ReceivePackError> {
    let text = std::str::from_utf8(line).map_err(|_| ReceivePackError::BadCommand)?;
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if let Some(oid) = trimmed.strip_prefix("shallow ")
        && refs.is_empty()
        && valid_oid(oid)
    {
        return Ok(());
    }
    let (cmd, caps) = match trimmed.split_once('\0') {
        Some((cmd, caps)) => (cmd, Some(caps)),
        None => (trimmed, None),
    };
    if let Some(caps) = caps
        && caps.split_whitespace().any(|c| c == "side-band-64k")
    {
        *sideband = true;
    }
    let mut fields = cmd.split_whitespace();
    let (Some(old), Some(new), Some(ref_name), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(ReceivePackError::BadCommand);
    };
    if !valid_oid(old) || !valid_oid(new) {
        return Err(ReceivePackError::BadCommand);
    }
    refs.push(ref_name.to_owned());
    Ok(())
}

pub fn frame_receive_pack_refusal(refs: &[String], reason: &str, sideband: bool) -> Vec<u8> {
    let mut report = Vec::new();
    push_pkt(&mut report, b"unpack ok\n");
    for r in refs {
        let line = format!("ng {r} {reason}\n");
        push_pkt(&mut report, line.as_bytes());
    }
    report.extend_from_slice(b"0000");
    if !sideband {
        return report;
    }
    let mut framed = Vec::with_capacity(report.len() + 16);
    for chunk in report.chunks(SIDEBAND_CHUNK) {
        let mut payload = Vec::with_capacity(chunk.len() + 1);
        payload.push(0x01);
        payload.extend_from_slice(chunk);
        push_pkt(&mut framed, &payload);
    }
    framed.extend_from_slice(b"0000");
    framed
}

fn push_pkt(buf: &mut Vec<u8>, payload: &[u8]) {
    let total = payload.len() + 4;
    let hdr = format!("{total:04x}");
    buf.extend_from_slice(hdr.as_bytes());
    buf.extend_from_slice(payload);
}

pub fn valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn valid_path_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn ref_safe(name: &str) -> bool {
    valid_path_part(name)
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.contains("..")
}

pub fn takes_name(branch: &str, name: &str) -> bool {
    if branch == name {
        return true;
    }
    branch
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(ref_safe)
}

pub fn is_protected_branch(branch: &str, default_branch: Option<&str>) -> bool {
    matches!(branch, "main" | "master" | "HEAD")
        || default_branch.is_some_and(|d| !d.is_empty() && branch == d)
}

pub struct PushPolicyInput<'a> {
    pub session_id: &'a str,
    pub session_name: &'a str,
    pub other_sessions: &'a [(&'a str, &'a str)],
    pub owned_pr_branches: &'a [&'a str],
    pub default_branch: Option<&'a str>,
}

pub fn check_push_branch(branch: &str, policy: &PushPolicyInput<'_>) -> Result<(), String> {
    if is_protected_branch(branch, policy.default_branch) {
        return Err(push_refusal_message(policy.session_name));
    }
    if !ref_safe(branch) {
        return Err(push_refusal_message(policy.session_name));
    }
    if takes_name(branch, policy.session_name) {
        if let Some((_, other_name)) = policy.other_sessions.iter().find(|(id, other_name)| {
            *id != policy.session_id
                && other_name.len() > policy.session_name.len()
                && takes_name(branch, other_name)
        }) {
            return Err(format!("branch {branch} belongs to session {other_name}"));
        }
        return Ok(());
    }
    if policy.owned_pr_branches.contains(&branch) {
        return Ok(());
    }
    Err(push_refusal_message(policy.session_name))
}

pub fn check_push_refs(refs: &[String], policy: &PushPolicyInput<'_>) -> Result<(), String> {
    for r in refs {
        let Some(branch) = r.strip_prefix("refs/heads/") else {
            return Err(push_refusal_message(policy.session_name));
        };
        check_push_branch(branch, policy)?;
    }
    Ok(())
}

pub fn push_refusal_message(session_name: &str) -> String {
    format!(
        "not owned by this session: it can push {session_name}, {session_name}-<topic>, or the branch of an open PR it owns; main, master, HEAD and the default branch are protected"
    )
}

pub fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
