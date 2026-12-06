use nacho_contracts::compute::ComputeState;
use nacho_contracts::runtime::{
    RegisterRuntimeReq, RuntimeDeploymentInventory, RuntimeReadiness, RuntimeTarget,
    UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const METHOD_SANDBOX_ENSURE: &str = "sandbox_ensure";
pub(crate) const METHOD_SANDBOX_LIST_TOOLS: &str = "sandbox_list_tools";
pub(crate) const METHOD_SANDBOX_INVOKE_TOOL: &str = "sandbox_invoke_tool";
pub(crate) const METHOD_SANDBOX_CAPACITY: &str = "sandbox_capacity";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxEnsureReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxEnsureRes {
    pub session_id: String,
    pub runtime_id: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxListToolsReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct SandboxCapacityRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub healthy: bool,
}

use crate::client;
use crate::compute;
use crate::host::{Gate, Host, HostError, call_void, decode, encode};
use crate::manifest::{
    CONFIG_KEY, DEFAULT_BASE_URL, DEFAULT_ENVIRONMENT, DEFAULT_IDLE_SLEEP_SECS,
    DEFAULT_INSTANCE_TYPE, DEFAULT_MAX_CONCURRENT, DEFAULT_TTL_SECS, DEFAULT_WORKSPACE_DIR, ID,
    NAMESPACE, RUNTIME_ID, SERVICE, VM_KEY_PREFIX,
};
use crate::store;
use crate::sweep;
use crate::tools;

fn default_base_url() -> String {
    DEFAULT_BASE_URL.to_owned()
}
fn default_instance_type() -> String {
    DEFAULT_INSTANCE_TYPE.to_owned()
}
fn default_environment() -> String {
    DEFAULT_ENVIRONMENT.to_owned()
}
fn default_workspace_dir() -> String {
    DEFAULT_WORKSPACE_DIR.to_owned()
}
fn default_idle_sleep_secs() -> u64 {
    DEFAULT_IDLE_SLEEP_SECS
}
fn default_ttl_secs() -> u64 {
    DEFAULT_TTL_SECS
}
fn default_max_concurrent() -> u32 {
    DEFAULT_MAX_CONCURRENT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoatRuntimeConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_instance_type")]
    pub instance_type: String,
    #[serde(default = "default_environment")]
    pub environment: String,
    #[serde(default = "default_workspace_dir")]
    pub workspace_dir: String,
    #[serde(default = "default_idle_sleep_secs")]
    pub idle_sleep_secs: u64,
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: u64,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
}

impl Default for BoatRuntimeConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: default_base_url(),
            instance_type: default_instance_type(),
            environment: default_environment(),
            workspace_dir: default_workspace_dir(),
            idle_sleep_secs: default_idle_sleep_secs(),
            ttl_secs: default_ttl_secs(),
            max_concurrent: default_max_concurrent(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VmRecord {
    pub session_id: String,
    pub sandbox_id: String,
    pub instance_type: String,
    #[serde(default)]
    pub awake: bool,
    #[serde(default)]
    pub last_active_ms: u64,
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let config = load_config(host).await?;
    register_target(host, &config).await?;
    sweep::schedule_sweep(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    sweep::cancel_sweep(host).await;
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
        "ui_action" => ui_action(host, gate, decode(input)?).await,
        "run_turn" | "resume" | "cancel_turn" => Err(HostError::new(
            "unsupported_direct_turn",
            "runtime-boat v1 implements the sandbox seam (use via acp-providers or sandbox-router)",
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
        other => encode(&UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        }),
    }
}

async fn configure<H: Host>(host: &H, config: BoatRuntimeConfig) -> Result<Value, HostError> {
    if config.base_url.trim().is_empty() || config.ttl_secs == 0 || config.max_concurrent == 0 {
        return Err(HostError::new(
            "invalid_config",
            "base_url must be non-empty and ttl_secs/max_concurrent must be positive",
        ));
    }
    store::put(host, NAMESPACE, CONFIG_KEY, &config).await?;
    register_target(host, &config).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Configured boat.dev runtime ({})", config.instance_type)),
        data: json!({
            "instance_type": config.instance_type,
            "configured": !config.api_key.trim().is_empty(),
        }),
    })
}

async fn disconnect<H: Host>(host: &H) -> Result<Value, HostError> {
    let _ = store::delete(host, NAMESPACE, CONFIG_KEY).await;
    let defaults = BoatRuntimeConfig::default();
    register_target(host, &defaults).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some("Disconnected boat.dev runtime".to_owned()),
        data: Value::Null,
    })
}

async fn sleep_all_action<H: Host>(host: &H, gate: &Gate) -> Result<Value, HostError> {
    let stopped = compute::sleep_all(host, gate).await?;
    let config = load_config(host).await?;
    register_target(host, &config).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!("Stopped {stopped} boat VM(s)")),
        data: json!({ "stopped": stopped }),
    })
}

async fn sandbox_ensure<H: Host>(
    host: &H,
    gate: &Gate,
    req: SandboxEnsureReq,
) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = load_config(host).await?;
    let record = ensure_vm_ready(host, gate, &config, &req.session_id).await?;
    encode(&SandboxEnsureRes {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        instance_id: Some(record.sandbox_id.clone()),
        detail: Some(format!("boat VM {} ({})", record.sandbox_id, record.instance_type)),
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
    validate_session_id(&req.session_id)?;
    let config = load_config(host).await?;
    let mut record = ensure_vm_ready(host, gate, &config, &req.session_id).await?;
    let res = tools::invoke(host, &config, &record, req).await?;
    record.last_active_ms = host.now_ms();
    save_vm(host, gate, &record).await?;
    encode(&res)
}

async fn sandbox_capacity<H: Host>(host: &H) -> Result<Value, HostError> {
    let config = load_config(host).await?;
    let configured = !config.api_key.trim().is_empty();
    let records: Vec<(String, VmRecord)> = store::list(host, NAMESPACE, VM_KEY_PREFIX)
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

async fn ensure_vm_ready<H: Host>(
    host: &H,
    gate: &Gate,
    config: &BoatRuntimeConfig,
    session_id: &str,
) -> Result<VmRecord, HostError> {
    let _hold = gate.hold().await;
    if let Some(mut existing) = load_vm(host, session_id).await?
        && let Some(remote) = client::get_sandbox(host, config, &existing.sandbox_id).await?
    {
        if compute::map_boat_status(&remote.status) == ComputeState::Sleeping {
            client::resume_sandbox(host, config, &existing.sandbox_id).await?;
        }
        existing.awake = true;
        existing.last_active_ms = host.now_ms();
        store::put(host, NAMESPACE, &vm_key(session_id), &existing).await?;
        return Ok(existing);
    }
    let created = client::create_sandbox(host, config).await?;
    let record = VmRecord {
        session_id: session_id.to_owned(),
        sandbox_id: created.id,
        instance_type: config.instance_type.clone(),
        awake: true,
        last_active_ms: host.now_ms(),
    };
    store::put(host, NAMESPACE, &vm_key(session_id), &record).await?;
    Ok(record)
}

pub(crate) async fn load_config<H: Host>(host: &H) -> Result<BoatRuntimeConfig, HostError> {
    Ok(store::get(host, NAMESPACE, CONFIG_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn load_vm<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<VmRecord>, HostError> {
    store::get(host, NAMESPACE, &vm_key(session_id)).await
}

pub(crate) async fn save_vm<H: Host>(
    host: &H,
    gate: &Gate,
    record: &VmRecord,
) -> Result<(), HostError> {
    let _hold = gate.hold().await;
    store::put(host, NAMESPACE, &vm_key(&record.session_id), record).await
}

pub(crate) fn vm_key(session_id: &str) -> String {
    format!("{VM_KEY_PREFIX}{session_id}")
}

pub(crate) async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(topics::UI_UPDATED, json!({ "kind": "runtime", "id": RUNTIME_ID }))
        .await
}

async fn register_target<H: Host>(
    host: &H,
    config: &BoatRuntimeConfig,
) -> Result<(), HostError> {
    let configured = !config.api_key.trim().is_empty();
    let records: Vec<(String, VmRecord)> = store::list(host, NAMESPACE, VM_KEY_PREFIX)
        .await
        .unwrap_or_default();
    let active = u32::try_from(records.iter().filter(|(_, r)| r.awake).count()).unwrap_or(u32::MAX);
    let total = u32::try_from(records.len()).unwrap_or(u32::MAX);
    let inventory = configured.then(|| RuntimeDeploymentInventory {
        runtime_id: RUNTIME_ID.to_owned(),
        endpoint: Some(config.base_url.clone()),
        active_instances: active,
        standby_instances: total.saturating_sub(active),
        total_instances: total,
        sleep_all_action: Some("sleep_all".to_owned()),
        ..RuntimeDeploymentInventory::default()
    });
    let target = RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "boat.dev".to_owned(),
        icon: "cloud".to_owned(),
        description: "Persistent Ubuntu VM sandboxes on boat.dev with idle auto-stop".to_owned(),
        priority: 60,
        readiness: if configured {
            RuntimeReadiness::Ready
        } else {
            RuntimeReadiness::NeedsAuth
        },
        status_detail: Some(if configured {
            format!("Connected ({})", config.instance_type)
        } else {
            "Set boat.dev API key to enable".to_owned()
        }),
        connect_action: Some("configure".to_owned()),
        connect_label: Some("Configure boat.dev".to_owned()),
        disconnect_action: Some("disconnect".to_owned()),
        deploy_plan: None,
        auth_prompt: None,
        inventory,
    };
    call_void(host, services::RUNTIMES, "register", &RegisterRuntimeReq { target }).await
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
