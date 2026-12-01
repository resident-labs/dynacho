use std::collections::{BTreeMap, BTreeSet};

use dyna_images_core::{DEFAULT_BUILD_TIMEOUT_MS, FileEntry, base64_encode, build_tar};
use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes};

use crate::host::{Host, HostError, call_json};

const IMAGE_EXISTS_TIMEOUT_MS: u64 = 15_000;
const PRUNE_TIMEOUT_MS: u64 = 30_000;

pub(crate) struct PodmanBuildReq<'a> {
    pub host_id: &'a str,
    pub tag: &'a str,
    pub files: &'a BTreeMap<String, FileEntry>,
    pub build_arg: Option<(&'a str, &'a str)>,
    pub timeout_ms: Option<u64>,
}

pub(crate) async fn image_exists<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    tag: &str,
) -> Result<bool, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec![
            "podman".to_owned(),
            "image".to_owned(),
            "exists".to_owned(),
            tag.to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(IMAGE_EXISTS_TIMEOUT_MS),
        stream_session_id: None,
    };
    let res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &req).await?;
    Ok(res.exit_code == 0)
}

pub(crate) async fn build_image<H: Host + ?Sized>(
    host: &H,
    req: PodmanBuildReq<'_>,
) -> Result<(), HostError> {
    let tar_bytes = build_tar(req.files)
        .map_err(|err| HostError::new("archive_failed", err.to_string()))?;
    let tar_b64 = base64_encode(&tar_bytes);
    let mut cmd = String::from(
        "d=$(mktemp -d) && trap 'rm -rf \"$d\"' EXIT && base64 -d | tar -xf - -C \"$d\" && podman build",
    );
    if let Some((arg_name, arg_val)) = req.build_arg {
        let pair = format!("{arg_name}={arg_val}");
        cmd.push_str(" --build-arg ");
        cmd.push_str(&shell_quote(&pair));
    }
    cmd.push_str(" -t ");
    cmd.push_str(&shell_quote(req.tag));
    cmd.push_str(" -f \"$d/Containerfile\" \"$d\"");
    let exec_req = HostExecReq {
        host_id: req.host_id.to_owned(),
        argv: vec!["sh".to_owned(), "-c".to_owned(), cmd],
        stdin: Some(tar_b64),
        timeout_ms: Some(req.timeout_ms.unwrap_or(DEFAULT_BUILD_TIMEOUT_MS)),
        stream_session_id: None,
    };
    let res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &exec_req).await?;
    if res.exit_code == 0 {
        return Ok(());
    }
    let reason = first_error_line(&res.stderr, &res.stdout, res.exit_code);
    Err(HostError::new("build_failed", reason))
}

pub(crate) async fn prune_images<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    name_prefix: &str,
    keep_tags: &[String],
) -> Result<Vec<String>, HostError> {
    let list_req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec![
            "podman".to_owned(),
            "images".to_owned(),
            "--format".to_owned(),
            "{{.Repository}}:{{.Tag}}".to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(PRUNE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &list_req).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "prune_failed",
            first_error_line(&res.stderr, &res.stdout, res.exit_code),
        ));
    }
    let keep: BTreeSet<&str> = keep_tags
        .iter()
        .map(|tag| strip_localhost(tag.as_str()))
        .collect();
    let match_prefix = format!("dyna-img-{name_prefix}");
    let mut removed = Vec::new();
    for line in res.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let short = strip_localhost(line);
        if !short.starts_with(&match_prefix) || keep.contains(short) {
            continue;
        }
        if rmi_tag(host, host_id, line).await? {
            removed.push(line.to_owned());
        }
    }
    Ok(removed)
}

async fn rmi_tag<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    tag: &str,
) -> Result<bool, HostError> {
    let rmi_req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec![
            "podman".to_owned(),
            "rmi".to_owned(),
            "-f".to_owned(),
            tag.to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(PRUNE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let rmi_res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &rmi_req).await?;
    Ok(rmi_res.exit_code == 0)
}

fn strip_localhost(tag: &str) -> &str {
    tag.strip_prefix("localhost/").unwrap_or(tag)
}

fn shell_quote(raw: &str) -> String {
    let escaped = raw.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn first_error_line(stderr: &str, stdout: &str, exit_code: i32) -> String {
    let source = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || format!("podman exited with status {exit_code}"),
            str::to_owned,
        )
}
