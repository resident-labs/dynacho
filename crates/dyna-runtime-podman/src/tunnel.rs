use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};
use crate::manifest::TUNNEL_DIR;
use crate::podman::{fnv1a_32, shell_quote};

const TUNNEL_TIMEOUT_MS: u64 = 15_000;
const MAX_TUNNEL_ATTEMPTS: u8 = 8;

pub(crate) struct OpenTunnelParams<'a> {
    pub ssh_target: &'a str,
    pub ctl_socket: &'a str,
    pub local_port: u16,
    pub remote_port: u16,
    pub proxy_forward: Option<(u16, u16)>,
}

pub(crate) struct RetryTunnelParams<'a> {
    pub ssh_target: &'a str,
    pub ctl_socket: &'a str,
    pub session_id: &'a str,
    pub remote_port: u16,
    pub loopback_port: Option<u16>,
}

pub(crate) async fn open_tunnel_with_retry<H: Host>(
    host: &H,
    params: &RetryTunnelParams<'_>,
) -> Result<(u16, Option<u16>), HostError> {
    let mut last_error = HostError::new("ssh_tunnel_failed", "failed to open SSH tunnel");
    for attempt in 0..MAX_TUNNEL_ATTEMPTS {
        let local_port = derive_port(params.session_id, &format!("api:{attempt}"));
        let proxy_remote_port = params
            .loopback_port
            .map(|_| derive_port(params.session_id, &format!("proxy:{attempt}")));
        let open_params = OpenTunnelParams {
            ssh_target: params.ssh_target,
            ctl_socket: params.ctl_socket,
            local_port,
            remote_port: params.remote_port,
            proxy_forward: proxy_remote_port.zip(params.loopback_port),
        };
        match open_tunnel(host, &open_params).await {
            Ok(()) => return Ok((local_port, proxy_remote_port)),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

pub(crate) fn ctl_socket_path(container_name: &str) -> String {
    format!("{TUNNEL_DIR}/{container_name}.sock")
}

pub(crate) fn derive_port(session_id: &str, salt: &str) -> u16 {
    let hash = fnv1a_32(format!("{session_id}:{salt}").as_bytes());
    38_000_u16.saturating_add((hash % 20_000) as u16)
}

pub(crate) fn parse_loopback_url(url: &str) -> Option<(u16, String)> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let prefix_len = if lower.starts_with("http://127.0.0.1:") {
        "http://127.0.0.1:".len()
    } else if lower.starts_with("http://localhost:") {
        "http://localhost:".len()
    } else {
        return None;
    };
    let after = &trimmed[prefix_len..];
    let split_idx = after
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(after.len());
    if split_idx == 0 {
        return None;
    }
    let port = after[..split_idx].parse::<u16>().ok()?;
    let rest = after[split_idx..].to_owned();
    Some((port, rest))
}

pub(crate) fn rewrite_loopback_url(url: &str, target_port: u16) -> Option<String> {
    let (_, rest) = parse_loopback_url(url)?;
    Some(format!("http://host.containers.internal:{target_port}{rest}"))
}

pub(crate) async fn open_tunnel<H: Host>(
    host: &H,
    params: &OpenTunnelParams<'_>,
) -> Result<(), HostError> {
    let ctl = shell_quote(params.ctl_socket);
    let target = shell_quote(params.ssh_target);
    let dir = shell_quote(TUNNEL_DIR);
    let proxy_flag = match params.proxy_forward {
        Some((remote_p, local_p)) => format!(" -R 127.0.0.1:{remote_p}:127.0.0.1:{local_p}"),
        None => String::new(),
    };
    let command = format!(
        "mkdir -p {dir} && ssh -S {ctl} -O exit {target} 2>/dev/null || true; ssh -fN -M -o ExitOnForwardFailure=yes -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -S {ctl} -L 127.0.0.1:{}:127.0.0.1:{}{proxy_flag} {target}",
        params.local_port, params.remote_port
    );
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(TUNNEL_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    if res.exit_code == 0 {
        Ok(())
    } else {
        Err(HostError::new(
            "ssh_tunnel_failed",
            format!("failed to open SSH tunnel: {}", res.stderr.trim()),
        ))
    }
}

pub(crate) async fn is_tunnel_alive<H: Host>(
    host: &H,
    ssh_target: &str,
    ctl_socket: &str,
) -> bool {
    let command = format!(
        "ssh -S {} -O check {}",
        shell_quote(ctl_socket),
        shell_quote(ssh_target)
    );
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(5_000),
        session_id: None,
        stdin: None,
    };
    call_json::<_, _, ShellRunRes>(host, services::SHELL_LOCAL, "run", &req)
        .await
        .is_ok_and(|res| res.exit_code == 0)
}

pub(crate) async fn close_tunnel<H: Host>(host: &H, ssh_target: &str, ctl_socket: &str) {
    let command = format!(
        "ssh -S {} -O exit {} 2>/dev/null || true",
        shell_quote(ctl_socket),
        shell_quote(ssh_target)
    );
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(5_000),
        session_id: None,
        stdin: None,
    };
    let _ = call_json::<_, _, ShellRunRes>(host, services::SHELL_LOCAL, "run", &req).await;
}
