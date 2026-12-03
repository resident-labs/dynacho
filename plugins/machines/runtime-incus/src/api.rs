use nacho_contracts::runtime::{
    ComputeState, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, RegisterRuntimeReq, RuntimeDeployedResource,
    RuntimeDeploymentInventory, RuntimeReadiness, RuntimeTarget, SandboxCapacityRes,
    SandboxEnsureReq, SandboxEnsureRes, SandboxListToolsReq, UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{self, IncusInstance, instance_name_for_session};
use crate::cluster;
use crate::compute;
use crate::home;
use crate::host::{Gate, Host, HostError, call_void, decode, encode};
use crate::manifest::{
    CONFIG_KEY, DEFAULT_CPU_MILLI, DEFAULT_IDLE_STOP_SECS, DEFAULT_IMAGE, DEFAULT_IMAGE_SERVER,
    DEFAULT_MAX_CONCURRENT, DEFAULT_MEMORY_MB, DEFAULT_PIDS, DEFAULT_PROFILE, DEFAULT_PROJECT,
    DEFAULT_WORKSPACE_DIR, ID, INSTANCE_KEY_PREFIX, NAMESPACE, RUNTIME_ID, SERVICE,
};
use crate::store;
use crate::sweep;
use crate::tools;

fn default_project() -> String {
    DEFAULT_PROJECT.to_owned()
}
fn default_profile() -> String {
    DEFAULT_PROFILE.to_owned()
}
fn default_image() -> String {
    DEFAULT_IMAGE.to_owned()
}
fn default_image_server() -> String {
    DEFAULT_IMAGE_SERVER.to_owned()
}
fn default_workspace_dir() -> String {
    DEFAULT_WORKSPACE_DIR.to_owned()
}
fn default_idle_stop_secs() -> u64 {
    DEFAULT_IDLE_STOP_SECS
}
fn default_max_concurrent() -> u32 {
    DEFAULT_MAX_CONCURRENT
}
fn default_cpu_milli() -> u32 {
    DEFAULT_CPU_MILLI
}
fn default_memory_mb() -> u64 {
    DEFAULT_MEMORY_MB
}
fn default_pids() -> u32 {
    DEFAULT_PIDS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IncusRuntimeConfig {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_project")]
    pub project: String,
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default = "default_image_server")]
    pub image_server: String,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub vm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot: Option<String>,
    #[serde(default = "default_workspace_dir")]
    pub workspace_dir: String,
    #[serde(default = "default_idle_stop_secs")]
    pub idle_stop_secs: u64,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    #[serde(default = "default_cpu_milli")]
    pub cpu_milli: u32,
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u64,
    #[serde(default = "default_pids")]
    pub pids: u32,
    #[serde(default)]
    pub auth_token: String,
}

impl Default for IncusRuntimeConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            project: default_project(),
            image: default_image(),
            image_server: default_image_server(),
            profile: default_profile(),
            vm: false,
            base_snapshot: None,
            workspace_dir: default_workspace_dir(),
            idle_stop_secs: default_idle_stop_secs(),
            max_concurrent: default_max_concurrent(),
            cpu_milli: default_cpu_milli(),
            memory_mb: default_memory_mb(),
            pids: default_pids(),
            auth_token: String::new(),
        }
    }
}

impl IncusRuntimeConfig {
    pub(crate) fn is_configured(&self) -> bool {
        let ep = self.endpoint.trim();
        if ep.is_empty() {
            return false;
        }
        ep.starts_with("http://") || !self.auth_token.trim().is_empty()
    }

    pub(crate) fn auth_mode_label(&self) -> &'static str {
        if !self.auth_token.trim().is_empty() {
            "Bearer token"
        } else if self.endpoint.trim().starts_with("http://") {
            "HTTP proxy"
        } else {
            "Unconfigured"
        }
    }

    pub(crate) fn kind_label(&self) -> &'static str {
        if self.vm { "vm" } else { "container" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstanceRecord {
    pub session_id: String,
    pub instance_name: String,
    pub image: String,
    #[serde(default)]
    pub vm: bool,
    #[serde(default)]
    pub awake: bool,
    #[serde(default)]
    pub last_active_ms: u64,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CreateSnapshotReq {
    session_id: String,
    snapshot_name: String,
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let config = load_config(host).await?;
    register_target(host, &config, None).await?;
    home::register(host).await;
    sweep::schedule_sweep(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    sweep::cancel_sweep(host).await;
    home::unregister(host).await;
    let req = UnregisterRuntimeReq {
        id: RUNTIME_ID.to_owned(),
    };
    let _ = call_void(host, services::RUNTIMES, "unregister", &req).await;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    gate: &Gate,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "configure" => configure(host, decode(input)?).await,
        "disconnect" => disconnect(host).await,
        "sleep_all" => sleep_all_action(host, gate).await,
        "refresh_inventory" => refresh_inventory_action(host).await,
        "refresh_cluster" => home::refresh_cluster_action(host).await,
        "create_snapshot" => create_snapshot_action(host, decode(input)?).await,
        "render_ui" => home::render_ui(host, decode(input)?).await,
        "ui_action" => ui_action(host, gate, decode(input)?).await,
        "run_turn" | "resume" | "cancel_turn" => Err(HostError::new(
            "unsupported_direct_turn",
            "runtime-incus implements the sandbox seam (use via acp-providers or sandbox-router)",
        )),
        _ => dispatch_sandbox(host, gate, method, input).await,
    }
}

async fn dispatch_sandbox<H: Host>(
    host: &H,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        METHOD_SANDBOX_ENSURE => sandbox_ensure(host, gate, decode(input)?).await,
        METHOD_SANDBOX_LIST_TOOLS => sandbox_list_tools(decode(input)?),
        METHOD_SANDBOX_INVOKE_TOOL => sandbox_invoke_tool(host, gate, decode(input)?).await,
        METHOD_SANDBOX_CAPACITY => sandbox_capacity(host).await,
        "compute_status" => compute::status(host, decode(input)?).await,
        "sleep_compute" => compute::sleep(host, gate, decode(input)?).await,
        "pull_changes" => compute::pull_changes(host, decode(input)?).await,
        "remote_git_status" => compute::remote_git_status(host, decode(input)?).await,
        "remote_git_diff" => compute::remote_git_diff(host, decode(input)?).await,
        "clear" => compute::clear(host, gate, decode(input)?).await,
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn ui_action<H: Host>(
    host: &H,
    gate: &Gate,
    req: UiActionReq,
) -> Result<Value, HostError> {
    match req.action_id.as_str() {
        "configure" => {
            let cfg = if req.payload.is_null() {
                load_config(host).await?
            } else {
                decode(req.payload)?
            };
            configure(host, cfg).await
        }
        "disconnect" => disconnect(host).await,
        "sleep_all" => sleep_all_action(host, gate).await,
        "refresh_inventory" => refresh_inventory_action(host).await,
        home::ACTION_REFRESH_CLUSTER => home::refresh_cluster_action(host).await,
        "create_snapshot" => create_snapshot_action(host, decode(req.payload)?).await,
        other => encode(&UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        }),
    }
}

async fn configure<H: Host>(
    host: &H,
    config: IncusRuntimeConfig,
) -> Result<Value, HostError> {
    let has_snapshot = config
        .base_snapshot
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let empty_local = config
        .image
        .trim()
        .strip_prefix("local:")
        .is_some_and(|rest| rest.trim().is_empty());
    if config.endpoint.trim().is_empty()
        || config.max_concurrent == 0
        || config.cpu_milli == 0
        || config.memory_mb == 0
        || config.pids == 0
        || (!has_snapshot && (config.image.trim().is_empty() || empty_local))
    {
        return Err(HostError::new(
            "invalid_config",
            "endpoint must be non-empty, max_concurrent/cpu_milli/memory_mb/pids positive, and image or base_snapshot valid",
        ));
    }
    store::put(host, NAMESPACE, CONFIG_KEY, &config).await?;
    cluster::clear_snapshot(host).await;
    register_target(host, &config, None).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!(
            "Configured Incus runtime ({}, {})",
            config.kind_label(),
            config.auth_mode_label()
        )),
        data: json!({
            "kind": config.kind_label(),
            "auth_mode": config.auth_mode_label(),
            "configured": config.is_configured(),
        }),
    })
}

async fn disconnect<H: Host>(host: &H) -> Result<Value, HostError> {
    let _ = store::delete(host, NAMESPACE, CONFIG_KEY).await;
    cluster::clear_snapshot(host).await;
    let defaults = IncusRuntimeConfig::default();
    register_target(host, &defaults, None).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some("Disconnected Incus runtime".to_owned()),
        data: Value::Null,
    })
}

async fn sleep_all_action<H: Host>(host: &H, gate: &Gate) -> Result<Value, HostError> {
    let stopped = compute::sleep_all(host, gate).await?;
    let config = load_config(host).await?;
    register_target(host, &config, None).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Stopped {stopped} Incus instance(s)")),
        data: json!({ "stopped": stopped }),
    })
}

async fn refresh_inventory_action<H: Host>(host: &H) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let remote = if config.is_configured() {
        Some(client::list_instances(host, &config).await?)
    } else {
        None
    };
    let count = remote.as_ref().map_or(0, Vec::len);
    register_target(host, &config, remote.as_deref()).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Refreshed Incus inventory ({count} instance(s))")),
        data: json!({ "instances": count }),
    })
}

async fn create_snapshot_action<H: Host>(
    host: &H,
    req: CreateSnapshotReq,
) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let snap = req.snapshot_name.trim();
    if snap.is_empty() || snap.contains('/') || snap.chars().any(char::is_whitespace) {
        return Err(HostError::new(
            "invalid_input",
            "snapshot_name must be non-empty without '/' or whitespace",
        ));
    }
    let config = load_config(host).await?;
    let record = load_instance(host, &req.session_id).await?.ok_or_else(|| {
        HostError::new(
            "not_found",
            format!("no Incus instance found for session '{}'", req.session_id),
        )
    })?;
    client::create_snapshot(host, &config, &record.instance_name, snap).await?;
    let source_ref = format!("{}/{snap}", record.instance_name);
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Created snapshot {source_ref}")),
        data: json!({ "source": source_ref }),
    })
}

async fn sandbox_ensure<H: Host>(
    host: &H,
    gate: &Gate,
    req: SandboxEnsureReq,
) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = load_config(host).await?;
    let record = ensure_instance_ready(host, gate, &config, &req.session_id).await?;
    let kind = if record.vm { "vm" } else { "container" };
    let instance_id = if record.created_at.is_empty() {
        record.instance_name.clone()
    } else {
        format!("{}@{}", record.instance_name, record.created_at)
    };
    encode(&SandboxEnsureRes {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        instance_id: Some(instance_id),
        detail: Some(format!("Incus {kind} {}", record.instance_name)),
    })
}

fn sandbox_list_tools(req: SandboxListToolsReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    encode(&tools::list_defs())
}

async fn sandbox_invoke_tool<H: Host>(
    host: &H,
    gate: &Gate,
    req: InvokeToolReq,
) -> Result<Value, HostError> {
    let run_command = req.tool_name == "run_command";
    let before_dispatch = |error: HostError| {
        if run_command {
            HostError::new("sandbox_exec_not_dispatched", error.message)
        } else {
            error
        }
    };
    validate_session_id(&req.session_id).map_err(before_dispatch)?;
    let config = load_config(host).await.map_err(before_dispatch)?;
    let use_awake_instance = run_command || matches!(req.tool_name.as_str(), "read_file" | "write_file");
    let (mut record, outcome) = if use_awake_instance
        && let Some(cached) = load_instance(host, &req.session_id)
            .await
            .map_err(before_dispatch)?
        && cached.awake
    {
        match tools::invoke(host, &config, &cached, req.clone()).await {
            Err(err) if err.code == client::ERR_INSTANCE_UNAVAILABLE => {
                let ensured = ensure_instance_ready(host, gate, &config, &req.session_id)
                    .await
                    .map_err(before_dispatch)?;
                let outcome = tools::invoke(host, &config, &ensured, req).await;
                (ensured, outcome)
            }
            outcome => (cached, outcome),
        }
    } else {
        let ensured = ensure_instance_ready(host, gate, &config, &req.session_id)
            .await
            .map_err(before_dispatch)?;
        let outcome = tools::invoke(host, &config, &ensured, req).await;
        (ensured, outcome)
    };
    let res = outcome.map_err(|error| {
        if error.code == client::ERR_INSTANCE_UNAVAILABLE {
            before_dispatch(error)
        } else {
            error
        }
    })?;
    record.last_active_ms = host.now_ms();
    save_instance(host, gate, &record).await?;
    encode(&res)
}

async fn sandbox_capacity<H: Host>(host: &H) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let configured = config.is_configured();
    let records: Vec<(String, InstanceRecord)> = store::list(host, NAMESPACE, INSTANCE_KEY_PREFIX)
        .await
        .unwrap_or_default();
    let active_sessions = u32::try_from(records.iter().filter(|(_, r)| r.awake).count())
        .unwrap_or(u32::MAX);
    let available_slots = configured.then(|| config.max_concurrent.saturating_sub(active_sessions));
    encode(&SandboxCapacityRes {
        available_slots,
        active_sessions,
        healthy: configured,
    })
}

async fn ensure_instance_ready<H: Host>(
    host: &H,
    gate: &Gate,
    config: &IncusRuntimeConfig,
    session_id: &str,
) -> Result<InstanceRecord, HostError> {
    let _hold = gate.hold().await;
    if let Some(mut existing) = load_instance(host, session_id).await?
        && let Some(remote) = client::get_instance(host, config, &existing.instance_name).await?
    {
        if compute::map_incus_status(&remote.status) == ComputeState::Sleeping {
            client::start_instance(host, config, &existing.instance_name).await?;
        }
        if !remote.created_at.is_empty() {
            existing.created_at = remote.created_at;
        }
        existing.awake = true;
        existing.last_active_ms = host.now_ms();
        store::put(host, NAMESPACE, &instance_key(session_id), &existing).await?;
        return Ok(existing);
    }
    let name = instance_name_for_session(session_id);
    let created_at = adopt_or_create_instance(host, config, &name).await?;
    let record = InstanceRecord {
        session_id: session_id.to_owned(),
        instance_name: name,
        image: config
            .base_snapshot
            .clone()
            .unwrap_or_else(|| config.image.clone()),
        vm: config.vm,
        awake: true,
        last_active_ms: host.now_ms(),
        created_at,
    };
    store::put(host, NAMESPACE, &instance_key(session_id), &record).await?;
    Ok(record)
}

async fn adopt_or_create_instance<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
) -> Result<String, HostError> {
    if let Some(remote) = client::get_instance(host, config, name).await? {
        if compute::map_incus_status(&remote.status) == ComputeState::Sleeping {
            client::start_instance(host, config, name).await?;
        }
        return Ok(non_empty_created_at(remote.created_at, host.now_ms()));
    }
    client::create_instance(host, config, name).await?;
    client::ensure_workspace_dir(host, config, name).await?;
    let created_at = client::get_instance(host, config, name)
        .await
        .ok()
        .flatten()
        .map(|r| r.created_at)
        .unwrap_or_default();
    Ok(non_empty_created_at(created_at, host.now_ms()))
}

fn non_empty_created_at(raw: String, fallback_ms: u64) -> String {
    if raw.is_empty() {
        fallback_ms.to_string()
    } else {
        raw
    }
}

pub(crate) async fn load_config<H: Host>(host: &H) -> Result<IncusRuntimeConfig, HostError> {
    Ok(store::get(host, NAMESPACE, CONFIG_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn load_instance<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<InstanceRecord>, HostError> {
    store::get(host, NAMESPACE, &instance_key(session_id)).await
}

pub(crate) async fn save_instance<H: Host>(
    host: &H,
    gate: &Gate,
    record: &InstanceRecord,
) -> Result<(), HostError> {
    let _hold = gate.hold().await;
    store::put(host, NAMESPACE, &instance_key(&record.session_id), record).await
}

pub(crate) fn instance_key(session_id: &str) -> String {
    format!("{INSTANCE_KEY_PREFIX}{session_id}")
}

pub(crate) async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        topics::UI_UPDATED,
        json!({ "kind": "runtime", "id": RUNTIME_ID }),
    )
    .await
}

async fn register_target<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    remote_instances: Option<&[IncusInstance]>,
) -> Result<(), HostError> {
    let configured = config.is_configured();
    let inventory = build_inventory(host, config, remote_instances).await;
    let status_detail = if configured {
        let source = config
            .base_snapshot
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(config.image.as_str());
        format!(
            "Connected ({}, {}, {})",
            config.kind_label(),
            source,
            config.auth_mode_label()
        )
    } else {
        "Set Incus endpoint and bearer token or local proxy URL to enable".to_owned()
    };
    let target = RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Incus".to_owned(),
        icon: "server".to_owned(),
        description: "OCI containers and VMs on Incus with CoW snapshot clones and idle stop"
            .to_owned(),
        priority: 70,
        readiness: if configured {
            RuntimeReadiness::Ready
        } else {
            RuntimeReadiness::NeedsAuth
        },
        status_detail: Some(status_detail),
        connect_action: Some("configure".to_owned()),
        connect_label: Some("Configure Incus".to_owned()),
        disconnect_action: Some("disconnect".to_owned()),
        deploy_plan: None,
        auth_prompt: None,
        inventory,
    };
    call_void(
        host,
        services::RUNTIMES,
        "register",
        &RegisterRuntimeReq { target },
    )
    .await
}

async fn build_inventory<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    remote_instances: Option<&[IncusInstance]>,
) -> Option<RuntimeDeploymentInventory> {
    if !config.is_configured() {
        return None;
    }
    let (active, total, resources) = if let Some(instances) = remote_instances {
        let active = u32::try_from(
            instances
                .iter()
                .filter(|inst| compute::map_incus_status(&inst.status) == ComputeState::Awake)
                .count(),
        )
        .unwrap_or(u32::MAX);
        let total = u32::try_from(instances.len()).unwrap_or(u32::MAX);
        let rows = instances
            .iter()
            .map(|inst| RuntimeDeployedResource {
                kind: inst.instance_type.clone(),
                name: inst.name.clone(),
                status: inst.status.clone(),
                detail: (!inst.location.is_empty()).then(|| inst.location.clone()),
                tone: if compute::map_incus_status(&inst.status) == ComputeState::Awake {
                    "success".to_owned()
                } else {
                    "muted".to_owned()
                },
            })
            .collect();
        (active, total, rows)
    } else {
        let records: Vec<(String, InstanceRecord)> =
            store::list(host, NAMESPACE, INSTANCE_KEY_PREFIX)
                .await
                .unwrap_or_default();
        let active = u32::try_from(records.iter().filter(|(_, r)| r.awake).count())
            .unwrap_or(u32::MAX);
        let total = u32::try_from(records.len()).unwrap_or(u32::MAX);
        (active, total, Vec::new())
    };
    Some(RuntimeDeploymentInventory {
        runtime_id: RUNTIME_ID.to_owned(),
        account: Some(config.project.clone()),
        endpoint: Some(config.endpoint.clone()),
        active_instances: active,
        standby_instances: total.saturating_sub(active),
        total_instances: total,
        resources,
        refresh_action: Some("refresh_inventory".to_owned()),
        sleep_all_action: Some("sleep_all".to_owned()),
        note: Some(format!(
            "{} - {}",
            config.auth_mode_label(),
            config.kind_label()
        )),
    })
}

fn validate_session_id(session_id: &str) -> Result<(), HostError> {
    if session_id.is_empty()
        || matches!(session_id, "." | "..")
        || session_id
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#') || ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new(
            "invalid_input",
            "session_id must be non-empty without '/', '?', '#', whitespace, or control characters",
        ));
    }
    Ok(())
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new("unknown_method", format!("unsupported call {service}.{method}"))
}
