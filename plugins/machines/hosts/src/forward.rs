use std::collections::BTreeMap;

use dyna_compute_hosts_contracts::{
    ForwardCheckRes, ForwardIdReq, ForwardOpenReq, ForwardOpenRes, ForwardRenewReq, ForwardSpec,
    HostExecReq,
};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Gate, Host, HostError, call_json, call_void, encode};
use crate::manifest::{
    FORWARD_SWEEP_INTERVAL_MS, FORWARD_SWEEP_TIMER_ID, FORWARDS_PREFIX, ID, LOCAL_ID, NAMESPACE,
    TOPIC_FORWARD_SWEEP, TUNNEL_DIR,
};
use crate::shell::{fnv1a_32, quote};
use crate::ssh;
use crate::store;

const DEFAULT_FORWARD_TTL_SECS: u64 = 900;
const TUNNEL_TIMEOUT_MS: u64 = 15_000;
const CHECK_TIMEOUT_MS: u64 = 5_000;
const REMOTE_TIMEOUT_MS: u64 = 10_000;
const MAX_TUNNEL_ATTEMPTS: u8 = 8;
const PREPARE_SOCKET_SCRIPT: &str = "mkdir -p -- \"$(dirname -- \"$1\")\" && rm -f -- \"$1\"";
const WAIT_SOCKET_SCRIPT: &str =
    "for _ in {1..50}; do [ -S \"$1\" ] && exit 0; sleep 0.1; done; exit 1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ForwardRecord {
    forward_id: String,
    host_id: String,
    ssh_target: String,
    spec: ForwardSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ctl_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reverse_ports: BTreeMap<String, u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

pub(crate) async fn open<H: Host>(
    host: &H,
    gate: &Gate,
    req: ForwardOpenReq,
) -> Result<Value, HostError> {
    validate_forward_id(&req.forward_id)?;
    if let Some(0) = req.ttl_secs {
        return Err(HostError::new("invalid_request", "ttl_secs must be positive"));
    }
    let res = match req.spec {
        ForwardSpec::Tcp {
            remote_port,
            reverse_tcp,
        } => open_tcp(host, gate, &req.forward_id, &req.host_id, TcpSpec {
            remote_port,
            reverse_tcp,
            ttl_secs: req.ttl_secs,
        })
        .await?,
        ForwardSpec::ReverseUnix {
            local_socket,
            remote_socket,
            unit_name,
        } => open_reverse_unix(host, gate, &req.forward_id, &req.host_id, ReverseUnixSpec {
            local_socket,
            remote_socket,
            unit_name,
            ttl_secs: req.ttl_secs,
        })
        .await?,
    };
    encode(&res)
}

pub(crate) async fn renew<H: Host>(
    host: &H,
    gate: &Gate,
    req: ForwardRenewReq,
) -> Result<Value, HostError> {
    validate_forward_id(&req.forward_id)?;
    let ttl = req.ttl_secs.unwrap_or(DEFAULT_FORWARD_TTL_SECS);
    if ttl == 0 {
        return Err(HostError::new("invalid_request", "ttl_secs must be positive"));
    }
    let key = forward_key(&req.forward_id);
    let _hold = gate.hold().await;
    let Some(mut record) = store::get::<H, ForwardRecord>(host, NAMESPACE, &key).await? else {
        return Err(HostError::new(
            "forward_not_found",
            format!("forward {} not found", req.forward_id),
        ));
    };
    let expires_at = host.now_secs().saturating_add(ttl);
    record.expires_at = Some(expires_at);
    store::put(host, NAMESPACE, &key, &record).await?;
    Ok(json!({
        "forward_id": record.forward_id,
        "expires_at": expires_at,
    }))
}

pub(crate) async fn check<H: Host>(
    host: &H,
    gate: &Gate,
    req: ForwardIdReq,
) -> Result<Value, HostError> {
    validate_forward_id(&req.forward_id)?;
    let key = forward_key(&req.forward_id);
    let Some(record) = store::get::<H, ForwardRecord>(host, NAMESPACE, &key).await? else {
        return encode(&ForwardCheckRes { active: false });
    };
    if is_expired(&record, host.now_secs()) {
        close_and_delete(host, gate, &key, &record).await;
        return encode(&ForwardCheckRes { active: false });
    }
    let active = is_record_alive(host, &record).await;
    encode(&ForwardCheckRes { active })
}

pub(crate) async fn close<H: Host>(
    host: &H,
    gate: &Gate,
    req: ForwardIdReq,
) -> Result<Value, HostError> {
    validate_forward_id(&req.forward_id)?;
    let key = forward_key(&req.forward_id);
    let Some(record) = store::get::<H, ForwardRecord>(host, NAMESPACE, &key).await? else {
        return Ok(Value::Null);
    };
    close_and_delete(host, gate, &key, &record).await;
    Ok(Value::Null)
}

pub(crate) async fn schedule_sweep<H: Host>(host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(FORWARD_SWEEP_TIMER_ID.to_owned()),
        delay_ms: FORWARD_SWEEP_INTERVAL_MS,
        topic: TOPIC_FORWARD_SWEEP.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_sweep<H: Host>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) async fn on_event<H: Host>(host: &H, gate: &Gate, topic: &str) {
    if topic == TOPIC_FORWARD_SWEEP {
        let _ = sweep_expired(host, gate).await;
        schedule_sweep(host).await;
    }
}

pub(crate) async fn sweep_expired<H: Host>(host: &H, gate: &Gate) -> Vec<String> {
    let Ok(records) = store::list::<H, ForwardRecord>(host, NAMESPACE, FORWARDS_PREFIX).await
    else {
        return Vec::new();
    };
    let now = host.now_secs();
    let mut closed = Vec::new();
    for (key, record) in records {
        if is_expired(&record, now) {
            close_and_delete(host, gate, &key, &record).await;
            closed.push(record.forward_id);
        }
    }
    closed
}

struct TcpSpec {
    remote_port: u16,
    reverse_tcp: BTreeMap<String, u16>,
    ttl_secs: Option<u64>,
}

struct ReverseUnixSpec {
    local_socket: String,
    remote_socket: String,
    unit_name: String,
    ttl_secs: Option<u64>,
}

async fn open_tcp<H: Host>(
    host: &H,
    gate: &Gate,
    forward_id: &str,
    host_id: &str,
    spec: TcpSpec,
) -> Result<ForwardOpenRes, HostError> {
    if host_id == LOCAL_ID {
        return Ok(ForwardOpenRes {
            forward_id: forward_id.to_owned(),
            local_addr: Some(format!("127.0.0.1:{}", spec.remote_port)),
            local_port: Some(spec.remote_port),
            reverse_ports: spec.reverse_tcp,
            active: true,
            expires_at: None,
        });
    }
    let ssh_target = ssh::resolve_ssh_target(host, host_id).await?;
    let ttl = spec.ttl_secs.unwrap_or(DEFAULT_FORWARD_TTL_SECS);
    let expires_at = host.now_secs().saturating_add(ttl);
    let full_spec = ForwardSpec::Tcp {
        remote_port: spec.remote_port,
        reverse_tcp: spec.reverse_tcp.clone(),
    };
    let key = forward_key(forward_id);
    let query = ReuseQuery {
        key: &key,
        host_id,
        ssh_target: &ssh_target,
        full_spec: &full_spec,
        expires_at,
    };
    if let Some(reused) = try_reuse_tcp(host, gate, &query).await? {
        return Ok(reused);
    }
    let ctl = ctl_socket_path(forward_id);
    let (local_port, reverse_ports) =
        open_tcp_with_retry(host, forward_id, &ssh_target, &ctl, &spec).await?;
    let record = ForwardRecord {
        forward_id: forward_id.to_owned(),
        host_id: host_id.to_owned(),
        ssh_target,
        spec: full_spec,
        ctl_socket: Some(ctl),
        local_port: Some(local_port),
        reverse_ports: reverse_ports.clone(),
        expires_at: Some(expires_at),
    };
    let _hold = gate.hold().await;
    store::put(host, NAMESPACE, &key, &record).await?;
    Ok(tcp_open_res(forward_id, local_port, reverse_ports, Some(expires_at)))
}

struct ReuseQuery<'a> {
    key: &'a str,
    host_id: &'a str,
    ssh_target: &'a str,
    full_spec: &'a ForwardSpec,
    expires_at: u64,
}

async fn try_reuse_tcp<H: Host>(
    host: &H,
    gate: &Gate,
    query: &ReuseQuery<'_>,
) -> Result<Option<ForwardOpenRes>, HostError> {
    let Some(mut existing) = store::get::<H, ForwardRecord>(host, NAMESPACE, query.key).await?
    else {
        return Ok(None);
    };
    let Some(local_port) = existing.local_port else {
        return Ok(None);
    };
    if existing.host_id != query.host_id
        || existing.ssh_target != query.ssh_target
        || &existing.spec != query.full_spec
        || !is_record_alive(host, &existing).await
    {
        return Ok(None);
    }
    existing.expires_at = Some(query.expires_at);
    let _hold = gate.hold().await;
    store::put(host, NAMESPACE, query.key, &existing).await?;
    Ok(Some(tcp_open_res(
        &existing.forward_id,
        local_port,
        existing.reverse_ports,
        Some(query.expires_at),
    )))
}

fn tcp_open_res(
    forward_id: &str,
    local_port: u16,
    reverse_ports: BTreeMap<String, u16>,
    expires_at: Option<u64>,
) -> ForwardOpenRes {
    ForwardOpenRes {
        forward_id: forward_id.to_owned(),
        local_addr: Some(format!("127.0.0.1:{local_port}")),
        local_port: Some(local_port),
        reverse_ports,
        active: true,
        expires_at,
    }
}

async fn open_tcp_with_retry<H: Host>(
    host: &H,
    forward_id: &str,
    ssh_target: &str,
    ctl_socket: &str,
    spec: &TcpSpec,
) -> Result<(u16, BTreeMap<String, u16>), HostError> {
    let mut last_error = HostError::new("ssh_tunnel_failed", "failed to open SSH tunnel");
    for attempt in 0..MAX_TUNNEL_ATTEMPTS {
        let local_port = derive_port(forward_id, &format!("api:{attempt}"));
        let mut reverse_ports = BTreeMap::new();
        let mut reverse_flags = String::new();
        for (name, &local_p) in &spec.reverse_tcp {
            let remote_p = derive_port(forward_id, &format!("fwd:{name}:{attempt}"));
            reverse_ports.insert(name.clone(), remote_p);
            reverse_flags.push_str(&format!(" -R 127.0.0.1:{remote_p}:127.0.0.1:{local_p}"));
        }
        let command = format!(
            "mkdir -p {} && ssh -S {} -O exit {} 2>/dev/null || true; ssh -fN -M -o ExitOnForwardFailure=yes -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -S {} -L 127.0.0.1:{local_port}:127.0.0.1:{}{reverse_flags} {}",
            quote(TUNNEL_DIR),
            quote(ctl_socket),
            quote(ssh_target),
            quote(ctl_socket),
            spec.remote_port,
            quote(ssh_target),
        );
        match run_local(host, command, TUNNEL_TIMEOUT_MS).await {
            Ok(res) if res.exit_code == 0 => return Ok((local_port, reverse_ports)),
            Ok(res) => {
                last_error = HostError::new(
                    "ssh_tunnel_failed",
                    format!("failed to open SSH tunnel: {}", res.stderr.trim()),
                );
            }
            Err(err) => last_error = err,
        }
    }
    Err(last_error)
}

async fn open_reverse_unix<H: Host>(
    host: &H,
    gate: &Gate,
    forward_id: &str,
    host_id: &str,
    spec: ReverseUnixSpec,
) -> Result<ForwardOpenRes, HostError> {
    if host_id == LOCAL_ID {
        return Err(HostError::new(
            "invalid_request",
            "reverse_unix forward requires a remote host",
        ));
    }
    validate_reverse_unix(&spec)?;
    let ssh_target = ssh::resolve_ssh_target(host, host_id).await?;
    let expires_at = spec
        .ttl_secs
        .map(|ttl| host.now_secs().saturating_add(ttl));
    let active = is_systemd_unit_active(host, &spec.unit_name).await?;
    let socket_ok = if active {
        remote_socket_exists(host, host_id, &spec.remote_socket).await?
    } else {
        false
    };
    if !active || !socket_ok {
        restart_reverse_unix(host, host_id, &ssh_target, &spec).await?;
        if !wait_remote_socket(host, host_id, &spec.remote_socket).await? {
            return Err(HostError::new(
                "forward_socket_missing",
                format!(
                    "remote socket {} missing after restarting forward for {host_id}",
                    spec.remote_socket
                ),
            ));
        }
    }
    let record = ForwardRecord {
        forward_id: forward_id.to_owned(),
        host_id: host_id.to_owned(),
        ssh_target,
        spec: ForwardSpec::ReverseUnix {
            local_socket: spec.local_socket,
            remote_socket: spec.remote_socket,
            unit_name: spec.unit_name,
        },
        ctl_socket: None,
        local_port: None,
        reverse_ports: BTreeMap::new(),
        expires_at,
    };
    let _hold = gate.hold().await;
    store::put(host, NAMESPACE, &forward_key(forward_id), &record).await?;
    Ok(ForwardOpenRes {
        forward_id: forward_id.to_owned(),
        local_addr: None,
        local_port: None,
        reverse_ports: BTreeMap::new(),
        active: true,
        expires_at,
    })
}

async fn restart_reverse_unix<H: Host>(
    host: &H,
    host_id: &str,
    ssh_target: &str,
    spec: &ReverseUnixSpec,
) -> Result<(), HostError> {
    let prepare = HostExecReq {
        host_id: host_id.to_owned(),
        argv: vec![
            "bash".to_owned(),
            "-c".to_owned(),
            PREPARE_SOCKET_SCRIPT.to_owned(),
            "_".to_owned(),
            spec.remote_socket.clone(),
        ],
        stdin: None,
        timeout_ms: Some(REMOTE_TIMEOUT_MS),
        stream_session_id: None,
    };
    let prep_res = ssh::run_on_host(host, &prepare).await?;
    if prep_res.exit_code != 0 {
        return Err(HostError::new(
            "forward_prepare_failed",
            format!(
                "failed to prepare remote socket dir for {host_id}: {}",
                prep_res.stderr.trim()
            ),
        ));
    }
    let unit = &spec.unit_name;
    let forward_arg = format!("{}:{}", spec.remote_socket, spec.local_socket);
    let command = format!(
        "systemctl --user stop {unit} 2>/dev/null || true; \
         systemctl --user reset-failed {unit} 2>/dev/null || true; \
         systemd-run --user --quiet --collect --unit={unit} \
         -p Restart=always -p RestartSec=2 -- \
         ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes \
         -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
         -o StreamLocalBindUnlink=yes -R {} -- {}",
        quote(&forward_arg),
        quote(ssh_target),
    );
    let res = run_local(host, command, TUNNEL_TIMEOUT_MS).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "forward_start_failed",
            format!("failed to start SSH forward for {host_id}: {}", res.stderr.trim()),
        ));
    }
    Ok(())
}

async fn is_record_alive<H: Host>(host: &H, record: &ForwardRecord) -> bool {
    match &record.spec {
        ForwardSpec::Tcp { .. } => {
            let Some(ctl) = record.ctl_socket.as_deref() else {
                return false;
            };
            let command = format!("ssh -S {} -O check {}", quote(ctl), quote(&record.ssh_target));
            run_local(host, command, CHECK_TIMEOUT_MS)
                .await
                .is_ok_and(|res| res.exit_code == 0)
        }
        ForwardSpec::ReverseUnix { unit_name, .. } => {
            is_systemd_unit_active(host, unit_name).await.unwrap_or(false)
        }
    }
}

async fn close_and_delete<H: Host>(host: &H, gate: &Gate, key: &str, record: &ForwardRecord) {
    match &record.spec {
        ForwardSpec::Tcp { .. } => {
            if let Some(ctl) = record.ctl_socket.as_deref() {
                let command = format!(
                    "ssh -S {} -O exit {} 2>/dev/null || true",
                    quote(ctl),
                    quote(&record.ssh_target)
                );
                let _ = run_local(host, command, CHECK_TIMEOUT_MS).await;
            }
        }
        ForwardSpec::ReverseUnix { unit_name, .. } => {
            let command = format!(
                "systemctl --user stop {unit_name} 2>/dev/null || true; \
                 systemctl --user reset-failed {unit_name} 2>/dev/null || true"
            );
            let _ = run_local(host, command, TUNNEL_TIMEOUT_MS).await;
        }
    }
    let _hold = gate.hold().await;
    let _ = store::delete(host, NAMESPACE, key).await;
}

async fn is_systemd_unit_active<H: Host>(host: &H, unit_name: &str) -> Result<bool, HostError> {
    let command = format!("systemctl --user -q is-active {unit_name}");
    let res = run_local(host, command, TUNNEL_TIMEOUT_MS).await?;
    Ok(res.exit_code == 0)
}

async fn remote_socket_exists<H: Host>(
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
    let res = ssh::run_on_host(host, &req).await?;
    Ok(res.exit_code == 0)
}

async fn wait_remote_socket<H: Host>(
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
    let res = ssh::run_on_host(host, &req).await?;
    Ok(res.exit_code == 0)
}

async fn run_local<H: Host>(
    host: &H,
    command: String,
    timeout_ms: u64,
) -> Result<ShellRunRes, HostError> {
    let req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(timeout_ms),
        session_id: None,
        stdin: None,
    };
    call_json(host, services::SHELL_LOCAL, "run", &req).await
}

fn is_expired(record: &ForwardRecord, now: u64) -> bool {
    record.expires_at.is_some_and(|exp| exp <= now)
}

fn forward_key(forward_id: &str) -> String {
    format!("{FORWARDS_PREFIX}{forward_id}")
}

fn ctl_socket_path(forward_id: &str) -> String {
    let sanitized: String = forward_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    format!("{TUNNEL_DIR}/{sanitized}.sock")
}

fn derive_port(forward_id: &str, salt: &str) -> u16 {
    let hash = fnv1a_32(format!("{forward_id}:{salt}").as_bytes());
    38_000_u16.saturating_add((hash % 20_000) as u16)
}

fn validate_forward_id(forward_id: &str) -> Result<(), HostError> {
    if forward_id.trim().is_empty()
        || forward_id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new(
            "invalid_request",
            "forward_id must be non-empty and contain no whitespace/control chars",
        ));
    }
    Ok(())
}

fn validate_reverse_unix(spec: &ReverseUnixSpec) -> Result<(), HostError> {
    if spec.local_socket.trim().is_empty()
        || spec.remote_socket.trim().is_empty()
        || spec.local_socket.contains(':')
        || spec.remote_socket.contains(':')
    {
        return Err(HostError::new(
            "invalid_request",
            "local_socket and remote_socket must be non-empty and not contain ':'",
        ));
    }
    if spec.unit_name.trim().is_empty()
        || !spec
            .unit_name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '@'))
    {
        return Err(HostError::new(
            "invalid_request",
            "unit_name must be non-empty [a-zA-Z0-9._@-]",
        ));
    }
    Ok(())
}
