use std::collections::BTreeMap;

use dyna_compute_hosts_contracts::{ComputeHost, HostExecReq, HostExecRes};
use nacho_contracts::exec::ExecOutputChunk;
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{emit_updated, load_hosts, load_overrides};
use crate::host::{Gate, Host, HostError, call_json, encode};
use crate::manifest::{
    CONFIGS_KEY, HOSTS_KEY, LEGACY_SSH_NAMESPACE, LOCAL_ENABLED_KEY, LOCAL_ID, LOCAL_LABEL,
    NAMESPACE, PROBE_TIMEOUT_MS,
};
use crate::shell;
use crate::store;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SshHostConfig {
    pub id: String,
    pub label: String,
    pub ssh_target: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoveHostReq {
    pub id: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RefreshReq {
    #[serde(default)]
    pub host_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ListConfigsRes {
    hosts: Vec<SshHostConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RefreshRes {
    hosts: Vec<ComputeHost>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EnableLocalReq {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn migrate_legacy_state<H: Host>(host: &H) -> Result<(), HostError> {
    let existing_configs: Option<BTreeMap<String, SshHostConfig>> =
        store::get(host, NAMESPACE, CONFIGS_KEY).await?;
    if existing_configs.is_none()
        && let Some(legacy) =
            store::get::<H, BTreeMap<String, SshHostConfig>>(host, LEGACY_SSH_NAMESPACE, CONFIGS_KEY)
                .await?
    {
        store::put(host, NAMESPACE, CONFIGS_KEY, &legacy).await?;
    }
    let existing_local: Option<bool> = store::get(host, NAMESPACE, LOCAL_ENABLED_KEY).await?;
    if existing_local.is_none()
        && let Some(legacy_local) =
            store::get::<H, bool>(host, LEGACY_SSH_NAMESPACE, LOCAL_ENABLED_KEY).await?
    {
        store::put(host, NAMESPACE, LOCAL_ENABLED_KEY, &legacy_local).await?;
    }
    Ok(())
}

pub(crate) async fn mount<H: Host>(host: &H, gate: &Gate) -> Result<(), HostError> {
    migrate_legacy_state(host).await?;
    if is_local_enabled(host).await? {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        let _ = upsert_host(host, gate, local).await;
    }
    let configs = load_configs(host).await?;
    for cfg in configs.values() {
        let entry = probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await;
        let _ = upsert_host(host, gate, entry).await;
    }
    Ok(())
}

pub(crate) async fn enable_local<H: Host>(
    host: &H,
    gate: &Gate,
    request: EnableLocalReq,
) -> Result<Value, HostError> {
    store::put(host, NAMESPACE, LOCAL_ENABLED_KEY, &request.enabled).await?;
    if request.enabled {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        upsert_host(host, gate, local.clone()).await?;
        encode(&local)
    } else {
        remove_host_entry(host, gate, LOCAL_ID).await?;
        Ok(Value::Null)
    }
}

pub(crate) async fn add_host<H: Host>(
    host: &H,
    gate: &Gate,
    config: SshHostConfig,
) -> Result<Value, HostError> {
    let config = validate_config(config)?;
    {
        let _hold = gate.hold().await;
        let mut configs = load_configs(host).await?;
        configs.insert(config.id.clone(), config.clone());
        store::put(host, NAMESPACE, CONFIGS_KEY, &configs).await?;
    }
    let entry = probe_and_build(host, &config.id, &config.label, Some(&config.ssh_target)).await;
    upsert_host(host, gate, entry.clone()).await?;
    encode(&entry)
}

pub(crate) async fn remove_host<H: Host>(
    host: &H,
    gate: &Gate,
    request: RemoveHostReq,
) -> Result<Value, HostError> {
    if request.id == LOCAL_ID {
        store::put(host, NAMESPACE, LOCAL_ENABLED_KEY, &false).await?;
        remove_host_entry(host, gate, LOCAL_ID).await?;
        return Ok(Value::Null);
    }
    {
        let _hold = gate.hold().await;
        let mut configs = load_configs(host).await?;
        configs.remove(&request.id);
        store::put(host, NAMESPACE, CONFIGS_KEY, &configs).await?;
    }
    remove_host_entry(host, gate, &request.id).await?;
    Ok(Value::Null)
}

pub(crate) async fn list_configs<H: Host>(host: &H) -> Result<Value, HostError> {
    let hosts = load_configs(host).await?.into_values().collect();
    encode(&ListConfigsRes { hosts })
}

pub(crate) async fn refresh<H: Host>(
    host: &H,
    gate: &Gate,
    request: RefreshReq,
) -> Result<Value, HostError> {
    let configs = load_configs(host).await?;
    let local_enabled = is_local_enabled(host).await?;
    let mut updated = Vec::new();
    if let Some(host_id) = request.host_id {
        let entry = refresh_one(host, gate, &configs, local_enabled, &host_id).await?;
        updated.push(entry);
        return encode(&RefreshRes { hosts: updated });
    }
    if local_enabled {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        upsert_host(host, gate, local.clone()).await?;
        updated.push(local);
    }
    for cfg in configs.values() {
        let entry = probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await;
        upsert_host(host, gate, entry.clone()).await?;
        updated.push(entry);
    }
    encode(&RefreshRes { hosts: updated })
}

async fn refresh_one<H: Host>(
    host: &H,
    gate: &Gate,
    configs: &BTreeMap<String, SshHostConfig>,
    local_enabled: bool,
    host_id: &str,
) -> Result<ComputeHost, HostError> {
    let entry = if host_id == LOCAL_ID {
        if !local_enabled {
            return Err(HostError::new(
                "host_not_found",
                "local compute host is not enabled",
            ));
        }
        probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await
    } else {
        let Some(cfg) = configs.get(host_id) else {
            return Err(HostError::new(
                "host_not_found",
                format!("compute host {host_id} not found"),
            ));
        };
        probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await
    };
    upsert_host(host, gate, entry.clone()).await?;
    Ok(entry)
}

pub(crate) async fn exec<H: Host>(host: &H, request: HostExecReq) -> Result<Value, HostError> {
    if request.argv.is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "exec argv must be non-empty",
        ));
    }
    let hosts = load_hosts(host).await?;
    let Some(entry) = hosts.get(&request.host_id) else {
        return Err(HostError::new(
            "host_not_found",
            format!("compute host {} not found", request.host_id),
        ));
    };
    if !entry.reachable {
        return Err(HostError::new(
            "host_unavailable",
            format!("compute host {} is unreachable", request.host_id),
        ));
    }
    let res = run_on_host(host, &request).await?;
    encode(&res)
}

pub(crate) async fn run_on_host<H: Host>(
    host: &H,
    request: &HostExecReq,
) -> Result<HostExecRes, HostError> {
    let command = if request.host_id == LOCAL_ID {
        shell::join_argv(&request.argv)
    } else {
        let target = resolve_ssh_target(host, &request.host_id).await?;
        shell::ssh_command(&target, &request.argv)
    };
    let shell_req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: request.timeout_ms,
        session_id: None,
        stdin: request.stdin.clone(),
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &shell_req).await?;
    if let Some(session_id) = request.stream_session_id.as_deref() {
        emit_exec_output(host, session_id, &request.host_id, &res).await;
    }
    Ok(HostExecRes {
        stdout: res.stdout,
        stderr: res.stderr,
        exit_code: res.exit_code,
    })
}

pub(crate) async fn resolve_ssh_target<H: Host>(
    host: &H,
    host_id: &str,
) -> Result<String, HostError> {
    let configs = load_configs(host).await?;
    configs
        .get(host_id)
        .map(|cfg| cfg.ssh_target.clone())
        .ok_or_else(|| {
            HostError::new(
                "host_not_found",
                format!("ssh host {host_id} not found"),
            )
        })
}

async fn emit_exec_output<H: Host>(
    host: &H,
    session_id: &str,
    host_id: &str,
    res: &ShellRunRes,
) {
    if !res.stdout.is_empty() {
        let chunk = ExecOutputChunk {
            session_id: session_id.to_owned(),
            stream: "stdout".to_owned(),
            chunk: res.stdout.clone(),
            backend: Some(host_id.to_owned()),
        };
        if let Ok(value) = encode(&chunk) {
            let _ = host.emit(topics::EXEC_OUTPUT, value).await;
        }
    }
    if !res.stderr.is_empty() {
        let chunk = ExecOutputChunk {
            session_id: session_id.to_owned(),
            stream: "stderr".to_owned(),
            chunk: res.stderr.clone(),
            backend: Some(host_id.to_owned()),
        };
        if let Ok(value) = encode(&chunk) {
            let _ = host.emit(topics::EXEC_OUTPUT, value).await;
        }
    }
}

async fn probe_and_build<H: Host>(
    host: &H,
    id: &str,
    label: &str,
    ssh_target: Option<&str>,
) -> ComputeHost {
    let argv = shell::probe_argv();
    let command = match ssh_target {
        Some(target) => shell::ssh_command(target, &argv),
        None => shell::join_argv(&argv),
    };
    let shell_req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: Some(PROBE_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let exec_res = call_json::<_, _, ShellRunRes>(host, services::SHELL_LOCAL, "run", &shell_req)
        .await
        .ok()
        .filter(|res| res.exit_code == 0);
    let (reachable, cpu_milli, mem_total, mem_free) = match exec_res {
        Some(res) => match shell::parse_probe_output(&res.stdout) {
            Some((cpu, total, free)) => (true, cpu, total, free),
            None => (true, 0, 0, 0),
        },
        None => (false, 0, 0, 0),
    };
    ComputeHost {
        id: id.to_owned(),
        label: label.to_owned(),
        cpu_milli_total: cpu_milli,
        cpu_milli_free: cpu_milli,
        memory_mb_total: mem_total,
        memory_mb_free: mem_free,
        agents_enabled: id != LOCAL_ID,
        reachable,
    }
}

async fn upsert_host<H: Host>(
    host: &H,
    gate: &Gate,
    mut entry: ComputeHost,
) -> Result<(), HostError> {
    {
        let _hold = gate.hold().await;
        let overrides = load_overrides(host).await?;
        let mut hosts = load_hosts(host).await?;
        if let Some(&enabled) = overrides.get(&entry.id) {
            entry.agents_enabled = enabled;
        }
        hosts.insert(entry.id.clone(), entry);
        store::put(host, NAMESPACE, HOSTS_KEY, &hosts).await?;
    }
    emit_updated(host).await
}

async fn remove_host_entry<H: Host>(host: &H, gate: &Gate, id: &str) -> Result<(), HostError> {
    {
        let _hold = gate.hold().await;
        let mut hosts = load_hosts(host).await?;
        hosts.remove(id);
        store::put(host, NAMESPACE, HOSTS_KEY, &hosts).await?;
    }
    emit_updated(host).await
}

async fn is_local_enabled<H: Host>(host: &H) -> Result<bool, HostError> {
    Ok(store::get(host, NAMESPACE, LOCAL_ENABLED_KEY)
        .await?
        .unwrap_or(false))
}

async fn load_configs<H: Host>(host: &H) -> Result<BTreeMap<String, SshHostConfig>, HostError> {
    Ok(store::get(host, NAMESPACE, CONFIGS_KEY)
        .await?
        .unwrap_or_default())
}

fn validate_config(config: SshHostConfig) -> Result<SshHostConfig, HostError> {
    let id = config.id.trim().to_owned();
    let ssh_target = config.ssh_target.trim().to_owned();
    let label = if config.label.trim().is_empty() {
        id.clone()
    } else {
        config.label.trim().to_owned()
    };
    if id.is_empty()
        || id == LOCAL_ID
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(HostError::new(
            "invalid_request",
            "host id must be non-empty [a-zA-Z0-9._-] and not 'local'",
        ));
    }
    if ssh_target.is_empty()
        || ssh_target.starts_with('-')
        || ssh_target
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new(
            "invalid_request",
            "ssh_target must be non-empty, have no whitespace/control chars, and not start with '-'",
        ));
    }
    Ok(SshHostConfig {
        id,
        label,
        ssh_target,
    })
}
