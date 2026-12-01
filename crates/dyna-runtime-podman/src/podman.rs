use std::collections::BTreeMap;

use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;

use crate::customizer::BoxMountSpec;
use crate::host::{Host, HostError, call_json};

const PODMAN_TIMEOUT_MS: u64 = 60_000;

pub(crate) struct RunContainerParams<'a> {
    pub host_id: &'a str,
    pub session_id: &'a str,
    pub owner_id: &'a str,
    pub container_name: &'a str,
    pub volume_name: &'a str,
    pub image: &'a str,
    pub token: &'a str,
    pub cpu_milli: u32,
    pub memory_mb: u64,
    pub pids_limit: u32,
    pub extra_env: &'a BTreeMap<String, String>,
    pub extra_mounts: &'a [BoxMountSpec],
}

pub(crate) fn container_name(session_id: &str) -> String {
    let slug = slugify(session_id);
    let hash = fnv1a_32(session_id.as_bytes());
    format!("nacho-box-{slug}-{hash:08x}")
}

pub(crate) fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) async fn generate_token<H: Host>(host: &H) -> Result<String, HostError> {
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command: "od -An -tx1 -N 24 /dev/urandom | tr -d ' \\n'".to_owned(),
        timeout_ms: Some(5_000),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req)
        .await
        .map_err(|error| {
            HostError::new(
                "token_generation_failed",
                format!("failed to read /dev/urandom: {}", error.message),
            )
        })?;
    let token = res.stdout.trim();
    if res.exit_code == 0 && token.len() >= 32 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(token.to_owned())
    } else {
        Err(HostError::new(
            "token_generation_failed",
            "failed to generate random hex token from /dev/urandom",
        ))
    }
}

pub(crate) async fn inspect_status<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Option<String> {
    let argv = vec![
        "podman".to_owned(),
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{.State.Status}}".to_owned(),
        name.to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await.ok()?;
    if res.exit_code != 0 {
        return None;
    }
    let status = res.stdout.trim();
    if status.is_empty() {
        None
    } else {
        Some(status.to_owned())
    }
}

pub(crate) async fn start_container<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Result<(), HostError> {
    let argv = vec!["podman".to_owned(), "start".to_owned(), name.to_owned()];
    let res = host_exec(host, host_id, argv, None).await?;
    if res.exit_code == 0 {
        Ok(())
    } else {
        Err(HostError::new(
            "podman_start_failed",
            format!("podman start {name} failed: {}", res.stderr.trim()),
        ))
    }
}

pub(crate) struct ContainerInfo {
    pub status: String,
    pub image: Option<String>,
}

pub(crate) async fn inspect_container<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Option<ContainerInfo> {
    let argv = vec![
        "podman".to_owned(),
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{.State.Status}} {{.Image}}".to_owned(),
        name.to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await.ok()?;
    if res.exit_code != 0 {
        return None;
    }
    let (status, image) = res.stdout.trim().split_once(' ')?;
    Some(ContainerInfo {
        status: status.to_owned(),
        image: (!image.is_empty()).then(|| image.to_owned()),
    })
}

pub(crate) async fn configured_image_id<H: Host>(
    host: &H,
    host_id: &str,
    image: &str,
) -> Result<String, HostError> {
    let argv = vec![
        "podman".to_owned(),
        "image".to_owned(),
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{.Id}}".to_owned(),
        image.to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await?;
    let id = res.stdout.trim();
    if res.exit_code != 0 || id.is_empty() {
        return Err(HostError::new(
            "box_image_missing",
            format!(
                "box image {image} is not on host {host_id}: {}",
                res.stderr.trim()
            ),
        ));
    }
    Ok(id.to_owned())
}

pub(crate) async fn recreate_on_image<H: Host>(
    host: &H,
    params: &RunContainerParams<'_>,
    running: bool,
    was: &str,
) -> Result<(), HostError> {
    if running {
        stop_container(host, params.host_id, params.container_name).await?;
    }
    force_remove(host, params.host_id, params.container_name).await?;
    run_container(host, params).await?;
    host.log(
        "info",
        &format!(
            "recreated box {} on {} (was {was}), volume kept",
            params.container_name, params.image
        ),
    );
    Ok(())
}

pub(crate) async fn run_container<H: Host>(
    host: &H,
    params: &RunContainerParams<'_>,
) -> Result<(), HostError> {
    let first = run_container_once(host, params).await?;
    if first.exit_code == 0 {
        return Ok(());
    }
    if is_stuck_removing(&first) {
        let _ = force_remove(host, params.host_id, params.container_name).await;
        let retry = run_container_once(host, params).await?;
        if retry.exit_code == 0 {
            return Ok(());
        }
        return Err(HostError::new(
            "podman_run_failed",
            format!(
                "podman run {} failed after recovery (exit {}): {}",
                params.container_name,
                retry.exit_code,
                retry.stderr.trim()
            ),
        ));
    }
    Err(HostError::new(
        "podman_run_failed",
        format!(
            "podman run {} failed (exit {}): {}",
            params.container_name,
            first.exit_code,
            first.stderr.trim()
        ),
    ))
}

const RESERVED_ENV_KEYS: &[&str] = &["NACHO_API_TOKEN"];

pub(crate) fn format_env_file(
    token: &str,
    extra_env: &BTreeMap<String, String>,
) -> Result<String, HostError> {
    let mut env_stdin = format!("NACHO_API_TOKEN={token}\n");
    for (key, value) in extra_env {
        if key.is_empty()
            || key.chars().any(|c| c == '=' || c.is_whitespace() || c.is_control())
            || RESERVED_ENV_KEYS.contains(&key.as_str())
        {
            return Err(HostError::new(
                "invalid_customization",
                format!("invalid or reserved box env key '{key}'"),
            ));
        }
        if value.contains('\n') || value.contains('\r') || value.contains('\0') {
            return Err(HostError::new(
                "invalid_customization",
                format!("box env value for '{key}' must not contain newlines or NUL"),
            ));
        }
        env_stdin.push_str(&format!("{key}={value}\n"));
    }
    Ok(env_stdin)
}

pub(crate) fn validate_extra_mounts(mounts: &[BoxMountSpec]) -> Result<(), HostError> {
    for mount in mounts {
        if mount.host_path.is_empty()
            || mount.container_path.is_empty()
            || has_bad_mount_chars(&mount.host_path)
            || has_bad_mount_chars(&mount.container_path)
        {
            return Err(HostError::new(
                "invalid_customization",
                "box mount paths must be non-empty and must not contain ':', newlines, or NUL",
            ));
        }
    }
    Ok(())
}

fn has_bad_mount_chars(path: &str) -> bool {
    path.contains(':') || path.contains('\n') || path.contains('\r') || path.contains('\0')
}

async fn run_container_once<H: Host>(
    host: &H,
    params: &RunContainerParams<'_>,
) -> Result<HostExecRes, HostError> {
    validate_extra_mounts(params.extra_mounts)?;
    let env_stdin = format_env_file(params.token, params.extra_env)?;
    let script = build_run_script(params);
    let argv = vec!["sh".to_owned(), "-c".to_owned(), script];
    host_exec(host, params.host_id, argv, Some(env_stdin)).await
}

fn build_run_script(params: &RunContainerParams<'_>) -> String {
    let cpus = format!("{}.{:03}", params.cpu_milli / 1000, params.cpu_milli % 1000);
    let session_label = format!("nacho.session={}", params.session_id);
    let owner_label = format!("nacho.box.owner={}", params.owner_id);
    let vol_mount = format!("{}:/box", params.volume_name);
    let mut mount_flags = format!("-v {}", shell_quote(&vol_mount));
    for m in params.extra_mounts {
        if !m.host_path.is_empty() && !m.container_path.is_empty() {
            let spec = if m.read_only {
                format!("{}:{}:ro", m.host_path, m.container_path)
            } else {
                format!("{}:{}", m.host_path, m.container_path)
            };
            mount_flags.push_str(&format!(" -v {}", shell_quote(&spec)));
        }
    }
    format!(
        "tmp=$(mktemp) && chmod 600 \"$tmp\" && cat > \"$tmp\" && podman run --init --cgroup-manager=systemd -d --name {} --label nacho.box=1 --label {} --label {} --cpus {} --memory {}m --pids-limit {} {mount_flags} -p 127.0.0.1::7420 --network=pasta:--map-host-loopback,169.254.1.2 --env-file \"$tmp\" {} nacho-host-local serve --host 0.0.0.0 --port 7420 --db /box/state/nacho.db; rc=$?; rm -f \"$tmp\"; exit $rc",
        shell_quote(params.container_name),
        shell_quote(&session_label),
        shell_quote(&owner_label),
        cpus,
        params.memory_mb,
        params.pids_limit,
        shell_quote(params.image),
    )
}

fn is_stuck_removing(res: &HostExecRes) -> bool {
    if res.exit_code != 125 {
        return false;
    }
    let lower = res.stderr.to_ascii_lowercase();
    lower.contains("is in use") || lower.contains("removing")
}

pub(crate) async fn force_remove<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Result<(), HostError> {
    let argv = vec![
        "podman".to_owned(),
        "rm".to_owned(),
        "-f".to_owned(),
        "-t".to_owned(),
        "2".to_owned(),
        name.to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await?;
    if res.exit_code == 0 {
        Ok(())
    } else {
        Err(HostError::new(
            "podman_rm_failed",
            format!("podman rm {name} failed: {}", res.stderr.trim()),
        ))
    }
}

pub(crate) struct LabelledBox {
    pub container_name: String,
    pub session_id: String,
    pub owner_id: String,
}

pub(crate) async fn list_owned_boxes<H: Host>(
    host: &H,
    host_id: &str,
    owner_id: &str,
) -> Result<Vec<LabelledBox>, HostError> {
    let argv = vec![
        "podman".to_owned(),
        "ps".to_owned(),
        "-a".to_owned(),
        "--filter".to_owned(),
        "label=nacho.box=1".to_owned(),
        "--filter".to_owned(),
        format!("label=nacho.box.owner={owner_id}"),
        "--format".to_owned(),
        "{{.Names}}\t{{.Label \"nacho.session\"}}\t{{.Label \"nacho.box.owner\"}}".to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "podman_ps_failed",
            format!("podman ps failed on {host_id}: {}", res.stderr.trim()),
        ));
    }
    let mut out = Vec::new();
    for line in res.stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split('\t');
        let name = parts.next().unwrap_or_default().trim();
        let session = parts.next().unwrap_or_default().trim();
        let owner = parts.next().unwrap_or_default().trim();
        if !name.is_empty() {
            out.push(LabelledBox {
                container_name: name.to_owned(),
                session_id: session.to_owned(),
                owner_id: owner.to_owned(),
            });
        }
    }
    Ok(out)
}

pub(crate) async fn discover_port<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Result<u16, HostError> {
    let argv = vec![
        "podman".to_owned(),
        "port".to_owned(),
        name.to_owned(),
        "7420/tcp".to_owned(),
    ];
    let res = host_exec(host, host_id, argv, None).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "podman_port_failed",
            format!("podman port {name} failed: {}", res.stderr.trim()),
        ));
    }
    parse_port_output(&res.stdout).ok_or_else(|| {
        HostError::new(
            "podman_port_parse",
            format!("unable to parse podman port output: {}", res.stdout.trim()),
        )
    })
}

pub(crate) fn parse_port_output(stdout: &str) -> Option<u16> {
    let first_line = stdout.lines().next()?.trim();
    let (_, port_str) = first_line.rsplit_once(':')?;
    port_str.trim().parse::<u16>().ok()
}

pub(crate) async fn stop_container<H: Host>(
    host: &H,
    host_id: &str,
    name: &str,
) -> Result<(), HostError> {
    let argv = vec![
        "podman".to_owned(),
        "stop".to_owned(),
        "--ignore".to_owned(),
        "-t".to_owned(),
        "5".to_owned(),
        name.to_owned(),
    ];
    let _ = host_exec(host, host_id, argv, None).await?;
    Ok(())
}

pub(crate) async fn host_exec<H: Host>(
    host: &H,
    host_id: &str,
    argv: Vec<String>,
    stdin: Option<String>,
) -> Result<HostExecRes, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv,
        stdin,
        timeout_ms: Some(PODMAN_TIMEOUT_MS),
        stream_session_id: None,
    };
    call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &req).await
}

pub(crate) fn shell_quote(arg: &str) -> String {
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}
