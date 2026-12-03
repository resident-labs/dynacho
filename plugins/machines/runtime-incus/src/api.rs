use nacho_contracts::runtime::{
    ComputeState, RegisterRuntimeReq, RuntimeDeployedResource, RuntimeDeploymentInventory,
    RuntimeReadiness, RuntimeTarget, UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use sandbox_contracts::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxEnsureRes,
    SandboxListToolsReq,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{self, IncusInstance, instance_name_for_session};
use crate::cluster;
use crate::compute;
use crate::home;
use crate::host::{Gate, Host, HostError, call_void, decode, encode};
use crate::manifest::{
    CONFIG_KEY, DEFAULT_IDLE_STOP_SECS, DEFAULT_IMAGE, DEFAULT_IMAGE_SERVER,
    DEFAULT_MAX_CONCURRENT, DEFAULT_PROFILE, DEFAULT_PROJECT, DEFAULT_WORKSPACE_DIR, ID,
    INSTANCE_KEY_PREFIX, NAMESPACE, RUNTIME_ID, SERVICE, TOPIC_TOOL_TIMING,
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
    if config.endpoint.trim().is_empty()
        || config.max_concurrent == 0
        || (!has_snapshot && config.image.trim().is_empty())
    {
        return Err(HostError::new(
            "invalid_config",
            "endpoint must be non-empty, max_concurrent positive, and image or base_snapshot set",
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
    let (record, _) = ensure_instance_ready(host, gate, &config, &req.session_id).await?;
    let kind = if record.vm { "vm" } else { "container" };
    encode(&SandboxEnsureRes {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        detail: Some(format!("Incus {kind} {}", record.instance_name)),
    })
}

fn sandbox_list_tools(req: SandboxListToolsReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    encode(&tools::list_defs())
}

struct ToolTimingReport<'a> {
    session_id: &'a str,
    tool_name: &'a str,
    ok: bool,
    exit_code: Option<i32>,
    ensure_state: &'static str,
    total_ms: u64,
    ensure_ms: u64,
    invoke_ms: u64,
    save_ms: u64,
    exec: Option<client::ExecTimings>,
}

async fn sandbox_invoke_tool<H: Host>(
    host: &H,
    gate: &Gate,
    req: InvokeToolReq,
) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let started_ms = host.now_ms();
    let session_id = req.session_id.clone();
    let tool_name = req.tool_name.clone();
    let config = load_config(host).await?;
    let ensure_started = host.now_ms();
    let (mut record, ensure_state) =
        ensure_instance_ready(host, gate, &config, &session_id).await?;
    let ensure_ms = host.now_ms().saturating_sub(ensure_started);
    let invoke_started = host.now_ms();
    let (res, exec) = tools::invoke(host, &config, &record, req).await?;
    let invoke_ms = host.now_ms().saturating_sub(invoke_started);
    let save_started = host.now_ms();
    record.last_active_ms = save_started;
    save_instance(host, gate, &record).await?;
    let save_ms = host.now_ms().saturating_sub(save_started);
    let total_ms = host.now_ms().saturating_sub(started_ms);
    emit_tool_timing(
        host,
        &ToolTimingReport {
            session_id: &session_id,
            tool_name: &tool_name,
            ok: res.ok,
            exit_code: res.exit_code,
            ensure_state,
            total_ms,
            ensure_ms,
            invoke_ms,
            save_ms,
            exec,
        },
    )
    .await;
    encode(&res)
}

async fn emit_tool_timing<H: Host>(host: &H, report: &ToolTimingReport<'_>) {
    let mut payload = json!({
        "session_id": report.session_id,
        "tool": report.tool_name,
        "ok": report.ok,
        "exit_code": report.exit_code,
        "ensure_state": report.ensure_state,
        "total_ms": report.total_ms,
        "ensure_ms": report.ensure_ms,
        "invoke_ms": report.invoke_ms,
        "save_ms": report.save_ms,
    });
    let mut line = format!(
        "tool_timing session={} tool={} ok={} ensure_state={} total_ms={} ensure_ms={} invoke_ms={} save_ms={}",
        report.session_id,
        report.tool_name,
        report.ok,
        report.ensure_state,
        report.total_ms,
        report.ensure_ms,
        report.invoke_ms,
        report.save_ms,
    );
    if let Some(code) = report.exit_code {
        line.push_str(&format!(" exit={code}"));
    }
    if let Some(exec) = report.exec {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("exec_post_ms".to_owned(), json!(exec.post_ms));
            obj.insert("exec_wait_ms".to_owned(), json!(exec.wait_ms));
            obj.insert("log_get_ms".to_owned(), json!(exec.log_get_ms));
            obj.insert("log_delete_ms".to_owned(), json!(exec.log_delete_ms));
            obj.insert("stdout_bytes".to_owned(), json!(exec.stdout_bytes));
            obj.insert("stderr_bytes".to_owned(), json!(exec.stderr_bytes));
        }
        line.push_str(&format!(
            " exec_post_ms={} exec_wait_ms={} log_get_ms={} log_delete_ms={} stdout_bytes={} stderr_bytes={}",
            exec.post_ms,
            exec.wait_ms,
            exec.log_get_ms,
            exec.log_delete_ms,
            exec.stdout_bytes,
            exec.stderr_bytes,
        ));
    }
    host.log("info", &line);
    let _ = host.emit(TOPIC_TOOL_TIMING, payload).await;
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
) -> Result<(InstanceRecord, &'static str), HostError> {
    let _hold = gate.hold().await;
    if let Some(mut existing) = load_instance(host, session_id).await?
        && let Some(remote) = client::get_instance(host, config, &existing.instance_name).await?
    {
        let ensure_state = if compute::map_incus_status(&remote.status) == ComputeState::Sleeping {
            client::start_instance(host, config, &existing.instance_name).await?;
            "started"
        } else {
            "running"
        };
        existing.awake = true;
        existing.last_active_ms = host.now_ms();
        store::put(host, NAMESPACE, &instance_key(session_id), &existing).await?;
        return Ok((existing, ensure_state));
    }
    let name = instance_name_for_session(session_id);
    let ensure_state = if let Some(remote) = client::get_instance(host, config, &name).await? {
        if compute::map_incus_status(&remote.status) == ComputeState::Sleeping {
            client::start_instance(host, config, &name).await?;
            "reattached_started"
        } else {
            "reattached_running"
        }
    } else {
        client::create_instance(host, config, &name).await?;
        "created"
    };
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
    };
    store::put(host, NAMESPACE, &instance_key(session_id), &record).await?;
    Ok((record, ensure_state))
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
