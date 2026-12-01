use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};
use crate::manifest::FORWARD_UNIT_PREFIX;
use crate::scripts::shell_quote;

const LOCAL_TIMEOUT_MS: u64 = 15_000;
const REMOTE_TIMEOUT_MS: u64 = 10_000;
pub(crate) const PREPARE_SOCKET_SCRIPT: &str =
    "mkdir -p -- \"$(dirname -- \"$1\")\" && rm -f -- \"$1\"";
pub(crate) const WAIT_SOCKET_SCRIPT: &str =
    "for _ in {1..50}; do [ -S \"$1\" ] && exit 0; sleep 0.1; done; exit 1";

pub(crate) struct ForwardSpec<'a> {
    pub instance_id: &'a str,
    pub host_id: &'a str,
    pub ssh_target: &'a str,
    pub local_socket: &'a str,
    pub remote_socket: &'a str,
}

pub(crate) fn unit_name(instance_id: &str, host_id: &str) -> String {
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
    format!("{FORWARD_UNIT_PREFIX}{instance_id}-{sanitized}.service")
}

pub(crate) fn restart_command(spec: &ForwardSpec<'_>) -> String {
    let unit = unit_name(spec.instance_id, spec.host_id);
    let forward_arg = format!("{}:{}", spec.remote_socket, spec.local_socket);
    format!(
        "systemctl --user stop {unit} 2>/dev/null || true; \
         systemctl --user reset-failed {unit} 2>/dev/null || true; \
         systemd-run --user --quiet --collect --unit={unit} \
         -p Restart=always -p RestartSec=2 -- \
         ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes \
         -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
         -o StreamLocalBindUnlink=yes -R {} -- {}",
        shell_quote(&forward_arg),
        shell_quote(spec.ssh_target),
    )
}

pub(crate) fn stop_command(instance_id: &str, host_id: &str) -> String {
    let unit = unit_name(instance_id, host_id);
    format!(
        "systemctl --user stop {unit} 2>/dev/null || true; \
         systemctl --user reset-failed {unit} 2>/dev/null || true"
    )
}

pub(crate) async fn stop<H: Host>(
    host: &H,
    instance_id: &str,
    host_id: &str,
) -> Result<(), HostError> {
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command: stop_command(instance_id, host_id),
        timeout_ms: Some(LOCAL_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "forward_stop_failed",
            format!("failed to stop SSH forward for {host_id}: {}", res.stderr.trim()),
        ));
    }
    Ok(())
}

pub(crate) async fn is_active<H: Host>(
    host: &H,
    instance_id: &str,
    host_id: &str,
) -> Result<bool, HostError> {
    let unit = unit_name(instance_id, host_id);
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
    let res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &req).await?;
    Ok(res.exit_code == 0)
}

pub(crate) async fn wait_remote_socket<H: Host>(
    host: &H,
    host_id: &str,
    remote_socket: &str,
) -> Result<bool, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec![
            "bash".to_owned(),
            "-c".to_owned(),
            WAIT_SOCKET_SCRIPT.to_owned(),
            "_".to_owned(),
            remote_socket.to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let res: HostExecRes = call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &req).await?;
    Ok(res.exit_code == 0)
}

pub(crate) async fn restart<H: Host>(
    host: &H,
    spec: &ForwardSpec<'_>,
) -> Result<(), HostError> {
    let prepare = HostExecReq {
        host_id: spec.host_id.to_owned(),
        argv: vec![
            "bash".to_owned(),
            "-c".to_owned(),
            PREPARE_SOCKET_SCRIPT.to_owned(),
            "_".to_owned(),
            spec.remote_socket.to_owned(),
        ],
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let prep_res: HostExecRes =
        call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec", &prepare).await?;
    if prep_res.exit_code != 0 {
        return Err(HostError::new(
            "forward_prepare_failed",
            format!(
                "failed to prepare remote socket dir for {}: {}",
                spec.host_id,
                prep_res.stderr.trim()
            ),
        ));
    }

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
    let active = is_active(host, spec.instance_id, spec.host_id).await?;
    let socket_ok = if active {
        remote_socket_exists(host, spec.host_id, spec.remote_socket).await?
    } else {
        false
    };
    if active && socket_ok {
        return Ok(false);
    }
    restart(host, spec).await?;
    if !wait_remote_socket(host, spec.host_id, spec.remote_socket).await? {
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
