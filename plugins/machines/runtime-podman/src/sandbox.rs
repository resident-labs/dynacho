use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, ComputeHost, ListComputeHostsRes};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use sandbox_contracts::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxEnsureRes,
    SandboxListToolsReq,
};
use serde_json::Value;

use crate::api::{self, BoxRecord, PodmanRuntimeConfig};
use crate::box_bridge::{BoxCallServiceReq, box_call_service, validate_segment};
use crate::host::{Gate, Host, HostError, call_json, decode, encode};
use crate::manifest::{BOX_KEY_PREFIX, NAMESPACE, RUNTIME_ID};
use crate::store;

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Option<Result<Value, HostError>> {
    match method {
        METHOD_SANDBOX_ENSURE => Some(match decode(input) {
            Ok(req) => ensure(host, gate, req).await,
            Err(err) => Err(err),
        }),
        METHOD_SANDBOX_LIST_TOOLS => Some(match decode(input) {
            Ok(req) => list_tools(host, gate, req).await,
            Err(err) => Err(err),
        }),
        METHOD_SANDBOX_INVOKE_TOOL => Some(invoke_tool(host, gate, input).await),
        METHOD_SANDBOX_CAPACITY => Some(capacity(host).await),
        _ => None,
    }
}

pub(crate) async fn ensure<H: Host>(
    host: &H,
    gate: &Gate,
    request: SandboxEnsureReq,
) -> Result<Value, HostError> {
    validate_segment("session_id", &request.session_id)?;
    let config = api::load_config(host).await?;
    let record = api::ensure_box_ready(host, gate, &config, &request.session_id, None).await?;
    api::renew_reservation(host, &record).await;
    encode(&SandboxEnsureRes {
        session_id: request.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        detail: Some(format!("{} on {}", record.container_name, record.host_id)),
    })
}

pub(crate) async fn list_tools<H: Host>(
    host: &H,
    gate: &Gate,
    request: SandboxListToolsReq,
) -> Result<Value, HostError> {
    box_call_service(
        host,
        gate,
        BoxCallServiceReq {
            session_id: request.session_id,
            service: services::TOOLS.to_owned(),
            method: "list_defs".to_owned(),
            payload: Value::Null,
        },
    )
    .await
}

pub(crate) async fn invoke_tool<H: Host>(
    host: &H,
    gate: &Gate,
    input: Value,
) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input.clone())?;
    box_call_service(
        host,
        gate,
        BoxCallServiceReq {
            session_id: req.session_id,
            service: services::TOOLS.to_owned(),
            method: "invoke".to_owned(),
            payload: input,
        },
    )
    .await
}

pub(crate) async fn capacity<H: Host>(host: &H) -> Result<Value, HostError> {
    let config = api::load_config(host).await?;
    let hosts_res: ListComputeHostsRes = call_json(host, COMPUTE_HOSTS, "list", &Value::Null)
        .await
        .unwrap_or_default();
    let boxes: Vec<(String, BoxRecord)> = store::list(host, NAMESPACE, BOX_KEY_PREFIX)
        .await
        .unwrap_or_default();
    let active_sessions = u32::try_from(boxes.len()).unwrap_or(u32::MAX);
    let eligible: Vec<&ComputeHost> = hosts_res
        .hosts
        .iter()
        .filter(|h| is_eligible_host(h, config.host_id.as_deref()))
        .collect();
    let total_slots: u32 = eligible
        .iter()
        .map(|h| host_slots(h, &config))
        .fold(0u32, u32::saturating_add);
    encode(&SandboxCapacityRes {
        available_slots: Some(total_slots),
        active_sessions,
        healthy: !eligible.is_empty(),
    })
}

fn is_eligible_host(host: &ComputeHost, pinned_host_id: Option<&str>) -> bool {
    if !host.reachable || !host.agents_enabled {
        return false;
    }
    match pinned_host_id {
        Some(target) if !target.trim().is_empty() => host.id == target,
        _ => true,
    }
}

fn host_slots(host: &ComputeHost, config: &PodmanRuntimeConfig) -> u32 {
    if config.cpu_milli == 0 || config.memory_mb == 0 {
        return 0;
    }
    let cpu_slots = host.cpu_milli_free / config.cpu_milli;
    let mem_slots = u32::try_from(host.memory_mb_free / config.memory_mb).unwrap_or(u32::MAX);
    cpu_slots.min(mem_slots)
}
