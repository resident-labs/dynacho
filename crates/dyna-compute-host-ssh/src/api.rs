use std::collections::BTreeMap;

use dyna_caller::CallerPolicy;
use dyna_compute_hosts_contracts::{
    ComputeHost, HostExecReq, HostExecRes, RegisterComputeHostReq, UnregisterComputeHostReq,
};
use nacho_contracts::exec::ExecOutputChunk;
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{
    CONFIGS_KEY, ID, LOCAL_ENABLED_KEY, LOCAL_ID, LOCAL_LABEL, NAMESPACE, PROBE_TIMEOUT_MS, SERVICE,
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
struct RemoveHostReq {
    id: String,
}

#[derive(Debug, Deserialize)]
struct GetTargetReq {
    host_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GetTargetRes {
    host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_target: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RefreshReq {
    #[serde(default)]
    host_id: Option<String>,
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
struct EnableLocalReq {
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    if is_local_enabled(host).await? {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        let _ = register_host(host, local).await;
    }
    let configs = load_configs(host).await?;
    for cfg in configs.values() {
        let entry = probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await;
        let _ = register_host(host, entry).await;
    }
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    if is_local_enabled(host).await.unwrap_or(false) {
        unregister_host(host, LOCAL_ID).await;
    }
    if let Ok(configs) = load_configs(host).await {
        for id in configs.keys() {
            unregister_host(host, id).await;
        }
    }
    Ok(())
}

const CONFIGURE_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms"];
const TARGET_CALLERS: &[&str] = &["dyna.runtime-podman", "dyna.sharedfs"];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &[
                "add_host",
                "add_local",
                "enable_local",
                "remove_host",
                "refresh",
                "list_configs",
            ],
            CONFIGURE_CALLERS,
        )
        .allow("get_target", TARGET_CALLERS)
        .allow("exec", &["dyna.compute-hosts"])
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "add_host" => add_host(host, decode(input)?).await,
        "add_local" => enable_local(host, EnableLocalReq { enabled: true }).await,
        "enable_local" => {
            let req = if input.is_null() {
                EnableLocalReq { enabled: true }
            } else {
                decode(input)?
            };
            enable_local(host, req).await
        }
        "remove_host" => remove_host(host, decode(input)?).await,
        "list_configs" => list_configs(host).await,
        "get_target" => get_target(host, decode(input)?).await,
        "refresh" => {
            let req = if input.is_null() {
                RefreshReq::default()
            } else {
                decode(input)?
            };
            refresh(host, req).await
        }
        "exec" => exec(host, decode(input)?).await,
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn enable_local<H: Host>(host: &H, request: EnableLocalReq) -> Result<Value, HostError> {
    store::put(host, NAMESPACE, LOCAL_ENABLED_KEY, &request.enabled).await?;
    if request.enabled {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        register_host(host, local.clone()).await?;
        encode(&local)
    } else {
        unregister_host(host, LOCAL_ID).await;
        Ok(Value::Null)
    }
}

const MAX_CAS_RETRIES: usize = 8;

async fn add_host<H: Host>(host: &H, config: SshHostConfig) -> Result<Value, HostError> {
    let config = validate_config(config)?;
    for _ in 0..MAX_CAS_RETRIES {
        let (mut configs, ver) = load_configs_versioned(host).await?;
        configs.insert(config.id.clone(), config.clone());
        let op = store::put_op(NAMESPACE, CONFIGS_KEY, &configs, ver)?;
        if store::cas_batch(host, vec![op]).await? {
            let entry =
                probe_and_build(host, &config.id, &config.label, Some(&config.ssh_target)).await;
            register_host(host, entry.clone()).await?;
            return encode(&entry);
        }
    }
    Err(HostError::new(
        "cas_conflict",
        "compute-host-ssh.add_host exceeded CAS retry budget",
    ))
}

async fn remove_host<H: Host>(host: &H, request: RemoveHostReq) -> Result<Value, HostError> {
    if request.id == LOCAL_ID {
        store::put(host, NAMESPACE, LOCAL_ENABLED_KEY, &false).await?;
        unregister_host(host, LOCAL_ID).await;
        return Ok(Value::Null);
    }
    for _ in 0..MAX_CAS_RETRIES {
        let (mut configs, ver) = load_configs_versioned(host).await?;
        configs.remove(&request.id);
        let op = store::put_op(NAMESPACE, CONFIGS_KEY, &configs, ver)?;
        if store::cas_batch(host, vec![op]).await? {
            unregister_host(host, &request.id).await;
            return Ok(Value::Null);
        }
    }
    Err(HostError::new(
        "cas_conflict",
        "compute-host-ssh.remove_host exceeded CAS retry budget",
    ))
}

async fn list_configs<H: Host>(host: &H) -> Result<Value, HostError> {
    let hosts = load_configs(host).await?.into_values().collect();
    encode(&ListConfigsRes { hosts })
}

async fn get_target<H: Host>(host: &H, request: GetTargetReq) -> Result<Value, HostError> {
    if request.host_id == LOCAL_ID {
        return encode(&GetTargetRes {
            host_id: LOCAL_ID.to_owned(),
            ssh_target: None,
        });
    }
    let configs = load_configs(host).await?;
    let Some(cfg) = configs.get(&request.host_id) else {
        return Err(HostError::new(
            "host_not_found",
            format!("ssh host {} not found", request.host_id),
        ));
    };
    encode(&GetTargetRes {
        host_id: cfg.id.clone(),
        ssh_target: Some(cfg.ssh_target.clone()),
    })
}

async fn refresh<H: Host>(host: &H, request: RefreshReq) -> Result<Value, HostError> {
    let configs = load_configs(host).await?;
    let local_enabled = is_local_enabled(host).await?;
    let mut updated = Vec::new();
    if let Some(host_id) = request.host_id {
        let entry = refresh_one(host, &configs, local_enabled, &host_id).await?;
        updated.push(entry);
        return encode(&RefreshRes { hosts: updated });
    }
    if local_enabled {
        let local = probe_and_build(host, LOCAL_ID, LOCAL_LABEL, None).await;
        register_host(host, local.clone()).await?;
        updated.push(local);
    }
    for cfg in configs.values() {
        let entry = probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await;
        register_host(host, entry.clone()).await?;
        updated.push(entry);
    }
    encode(&RefreshRes { hosts: updated })
}

async fn refresh_one<H: Host>(
    host: &H,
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
                format!("ssh host {host_id} not found"),
            ));
        };
        probe_and_build(host, &cfg.id, &cfg.label, Some(&cfg.ssh_target)).await
    };
    register_host(host, entry.clone()).await?;
    Ok(entry)
}

async fn exec<H: Host>(host: &H, request: HostExecReq) -> Result<Value, HostError> {
    if request.argv.is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "exec argv must be non-empty",
        ));
    }
    let command = if request.host_id == LOCAL_ID {
        shell::join_argv(&request.argv)
    } else {
        let configs = load_configs(host).await?;
        let Some(cfg) = configs.get(&request.host_id) else {
            return Err(HostError::new(
                "host_not_found",
                format!("ssh host {} not found", request.host_id),
            ));
        };
        shell::ssh_command(&cfg.ssh_target, &request.argv)
    };
    let shell_req = ShellRunReq {
        cwd: "/tmp".to_owned(),
        command,
        timeout_ms: request.timeout_ms,
        session_id: None,
        stdin: request.stdin,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &shell_req).await?;
    if let Some(session_id) = request.stream_session_id.as_deref() {
        emit_exec_output(host, session_id, &request.host_id, &res).await;
    }
    encode(&HostExecRes {
        stdout: res.stdout,
        stderr: res.stderr,
        exit_code: res.exit_code,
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
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: label.to_owned(),
        cpu_milli_total: cpu_milli,
        cpu_milli_free: cpu_milli,
        memory_mb_total: mem_total,
        memory_mb_free: mem_free,
        agents_enabled: id != LOCAL_ID,
        reachable,
    }
}

async fn is_local_enabled<H: Host>(host: &H) -> Result<bool, HostError> {
    Ok(store::get(host, NAMESPACE, LOCAL_ENABLED_KEY)
        .await?
        .unwrap_or(false))
}

async fn register_host<H: Host>(host: &H, entry: ComputeHost) -> Result<(), HostError> {
    call_void(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "register",
        &RegisterComputeHostReq { host: entry },
    )
    .await
}

async fn unregister_host<H: Host>(host: &H, id: &str) {
    let _ = call_void(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "unregister",
        &UnregisterComputeHostReq { id: id.to_owned() },
    )
    .await;
}

async fn load_configs_versioned<H: Host>(
    host: &H,
) -> Result<(BTreeMap<String, SshHostConfig>, u64), HostError> {
    let (value, version) = store::get_versioned(host, NAMESPACE, CONFIGS_KEY).await?;
    Ok((value.unwrap_or_default(), version))
}

async fn load_configs<H: Host>(host: &H) -> Result<BTreeMap<String, SshHostConfig>, HostError> {
    Ok(load_configs_versioned(host).await?.0)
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

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
