use nacho_contracts::compute_hosts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};
use crate::manifest::FORWARD_UNIT_PREFIX;
use crate::scripts::shell_quote;

const LOCAL_TIMEOUT_MS: u64 = 15_000;
const REMOTE_TIMEOUT_MS: u64 = 10_000;

pub(crate) struct ForwardSpec<'a> {
    pub host_id: &'a str,
    pub ssh_target: &'a str,
    pub local_socket: &'a str,
    pub remote_socket: &'a str,
}

pub(crate) fn unit_name(host_id: &str) -> String {
    let sanitized: String = host_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    format!("{FORWARD_UNIT_PREFIX}{sanitized}.service")
}

pub(crate) fn restart_command(spec: &ForwardSpec<'_>) -> String {
    let unit = unit_name(spec.host_id);
    let forward_arg = format!("{}:{}", spec.remote_socket, spec.local_socket);
    format!(
        "systemctl --user stop {unit} 2>/dev/null || true; \
         systemctl --user reset-failed {unit} 2>/dev/null || true; \
         systemd-run --user --quiet --collect --unit={unit} \
         -p Restart=always -p RestartSec=2 -- \
         ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes \
         -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
         -o StreamLocalBindUnlink=yes -R {} {}",
        shell_quote(&forward_arg),
        shell_quote(spec.ssh_target),
    )
}

pub(crate) async fn is_active<H: Host>(host: &H, host_id: &str) -> Result<bool, HostError> {
    let unit = unit_name(host_id);
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command: format!("systemctl --user -q is-active {unit}"),
        timeout_ms: Some(LOCAL_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    Ok(res.exit_code == 0)
}

pub(crate) async fn remote_socket_exists<H: Host>(
    host: &H,
    host_id: &str,
    remote_socket: &str,
) -> Result<bool, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec!["test".to_owned(), "-S".to_owned(), remote_socket.to_owned()],
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let res: HostExecRes = call_json(host, services::COMPUTE_HOSTS, "exec", &req).await?;
    Ok(res.exit_code == 0)
}

pub(crate) async fn restart<H: Host>(
    host: &H,
    spec: &ForwardSpec<'_>,
) -> Result<(), HostError> {
    let cleanup = HostExecReq {
        host_id: spec.host_id.to_owned(),
        argv: vec![
            "rm".to_owned(),
            "-f".to_owned(),
            "--".to_owned(),
            spec.remote_socket.to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let _ = call_json::<_, _, HostExecRes>(host, services::COMPUTE_HOSTS, "exec", &cleanup).await;

    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command: restart_command(spec),
        timeout_ms: Some(LOCAL_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "forward_start_failed",
            format!("failed to start SSH forward for {}: {}", spec.host_id, res.stderr.trim()),
        ));
    }
    Ok(())
}

pub(crate) async fn ensure<H: Host>(
    host: &H,
    spec: &ForwardSpec<'_>,
) -> Result<bool, HostError> {
    let active = is_active(host, spec.host_id).await?;
    let socket_ok = if active {
        remote_socket_exists(host, spec.host_id, spec.remote_socket).await?
    } else {
        false
    };
    if active && socket_ok {
        return Ok(false);
    }
    restart(host, spec).await?;
    if !remote_socket_exists(host, spec.host_id, spec.remote_socket).await? {
        return Err(HostError::new(
            "forward_socket_missing",
            format!(
                "remote socket {} missing after restarting forward for {}",
                spec.remote_socket, spec.host_id
            ),
        ));
    }
    Ok(true)
}
