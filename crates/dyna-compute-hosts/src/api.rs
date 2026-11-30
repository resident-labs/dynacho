use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use dyna_caller::CallerPolicy;
use dyna_compute_hosts_contracts::{
    ComputeHost, HostExecReq, HostReservation, ListComputeHostsRes, ListReservationsRes,
    RegisterComputeHostReq, ReleaseHostReq, RenewHostReq, ReserveHostReq, ReserveWorkload,
    SetHostAgentsReq, UnregisterComputeHostReq,
};
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{
    AGENTS_OVERRIDES_KEY, HOSTS_KEY, ID, LOCAL, NAMESPACE, RESERVATIONS_KEY,
};
use crate::store;

const MAX_CAS_RETRIES: usize = 8;
const DEFAULT_TTL_SECS: u64 = 300;

const EXEC_CALLERS: &[&str] = &[
    "dyna.sharedfs",
    "dyna.ci",
    "dyna.images",
    "dyna.runtime-podman",
];
const RESERVE_CALLERS: &[&str] = &["dyna.ci", "dyna.runtime-podman"];
const REGISTER_CALLERS: &[&str] = &["dyna.compute-host-ssh"];
const CONFIGURE_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms"];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow("exec", EXEC_CALLERS)
        .allow_methods(&["reserve", "renew", "release"], RESERVE_CALLERS)
        .allow_methods(&["register", "unregister"], REGISTER_CALLERS)
        .allow("set_agents", CONFIGURE_CALLERS)
        .allow_any("list")
        .allow_any("list_reservations")
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != dyna_compute_hosts_contracts::COMPUTE_HOSTS {
        return Err(unknown(service, method));
    }
    match method {
        "register" => register(host, decode(input)?).await,
        "unregister" => unregister(host, decode(input)?).await,
        "list" => list(host).await,
        "set_agents" => set_agents(host, decode(input)?).await,
        "reserve" => reserve(host, decode(input)?).await,
        "renew" => renew(host, decode(input)?).await,
        "release" => release(host, decode(input)?).await,
        "list_reservations" => list_reservations(host).await,
        "exec" => exec(host, decode(input)?).await,
        _ => Err(unknown(dyna_compute_hosts_contracts::COMPUTE_HOSTS, method)),
    }
}

async fn register<H: Host>(
    host: &H,
    request: RegisterComputeHostReq,
) -> Result<Value, HostError> {
    let base = request.host;
    if base.id.trim().is_empty()
        || base.plugin_id.trim().is_empty()
        || base.service.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_request",
            "compute host id, plugin_id, and service must be non-empty",
        ));
    }
    for _ in 0..MAX_CAS_RETRIES {
        let overrides = load_overrides(host).await?.0;
        let (mut hosts, hosts_ver) = load_hosts(host).await?;
        let mut entry = base.clone();
        if let Some(&enabled) = overrides.get(&entry.id) {
            entry.agents_enabled = enabled;
        }
        hosts.insert(entry.id.clone(), entry);
        let op = store::put_op(NAMESPACE, HOSTS_KEY, &hosts, hosts_ver)?;
        if store::cas_batch(host, vec![op]).await? {
            emit_updated(host).await?;
            return Ok(Value::Null);
        }
    }
    Err(cas_conflict("register"))
}

async fn unregister<H: Host>(
    host: &H,
    request: UnregisterComputeHostReq,
) -> Result<Value, HostError> {
    for _ in 0..MAX_CAS_RETRIES {
        let (mut hosts, hosts_ver) = load_hosts(host).await?;
        hosts.remove(&request.id);
        let op = store::put_op(NAMESPACE, HOSTS_KEY, &hosts, hosts_ver)?;
        if store::cas_batch(host, vec![op]).await? {
            emit_updated(host).await?;
            return Ok(Value::Null);
        }
    }
    Err(cas_conflict("unregister"))
}

async fn list<H: Host>(host: &H) -> Result<Value, HostError> {
    let reservations = prune_expired(load_reservations(host).await?.0, host.now_secs());
    let hosts = effective_hosts(host, &reservations).await?;
    encode(&ListComputeHostsRes { hosts })
}

async fn set_agents<H: Host>(host: &H, request: SetHostAgentsReq) -> Result<Value, HostError> {
    for _ in 0..MAX_CAS_RETRIES {
        let (mut hosts, hosts_ver) = load_hosts(host).await?;
        let Some(entry) = hosts.get_mut(&request.host_id) else {
            return Err(HostError::new(
                "host_not_found",
                format!("compute host {} not found", request.host_id),
            ));
        };
        entry.agents_enabled = request.enabled;
        let (mut overrides, overrides_ver) = load_overrides(host).await?;
        overrides.insert(request.host_id.clone(), request.enabled);
        let ops = vec![
            store::put_op(NAMESPACE, HOSTS_KEY, &hosts, hosts_ver)?,
            store::put_op(NAMESPACE, AGENTS_OVERRIDES_KEY, &overrides, overrides_ver)?,
        ];
        if store::cas_batch(host, ops).await? {
            emit_updated(host).await?;
            return Ok(Value::Null);
        }
    }
    Err(cas_conflict("set_agents"))
}

async fn reserve<H: Host>(host: &H, request: ReserveHostReq) -> Result<Value, HostError> {
    if request.reservation_id.trim().is_empty() || request.cpu_milli == 0 || request.memory_mb == 0
    {
        return Err(HostError::new(
            "invalid_request",
            "reservation_id must be non-empty and cpu_milli/memory_mb must be positive",
        ));
    }
    let ttl = resolve_ttl(request.ttl_secs)?;
    for _ in 0..MAX_CAS_RETRIES {
        let now = host.now_secs();
        let (raw_res, res_ver) = load_reservations(host).await?;
        let mut reservations = prune_expired(raw_res, now);
        if let Some(existing) = reservations.get(&request.reservation_id) {
            return encode(existing);
        }
        let hosts = effective_hosts(host, &reservations).await?;
        let host_id = select_host(&hosts, &request)?;
        let reservation = HostReservation {
            reservation_id: request.reservation_id.clone(),
            host_id,
            cpu_milli: request.cpu_milli,
            memory_mb: request.memory_mb,
            expires_at: now.saturating_add(ttl),
        };
        reservations.insert(request.reservation_id.clone(), reservation.clone());
        let op = store::put_op(NAMESPACE, RESERVATIONS_KEY, &reservations, res_ver)?;
        if store::cas_batch(host, vec![op]).await? {
            emit_updated(host).await?;
            return encode(&reservation);
        }
    }
    Err(cas_conflict("reserve"))
}

async fn renew<H: Host>(host: &H, request: RenewHostReq) -> Result<Value, HostError> {
    if request.reservation_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "reservation_id must be non-empty",
        ));
    }
    let ttl = resolve_ttl(request.ttl_secs)?;
    for _ in 0..MAX_CAS_RETRIES {
        let now = host.now_secs();
        let (raw_res, res_ver) = load_reservations(host).await?;
        let mut reservations = prune_expired(raw_res, now);
        let Some(entry) = reservations.get_mut(&request.reservation_id) else {
            return Err(HostError::new(
                "reservation_not_found",
                format!("reservation {} not found or expired", request.reservation_id),
            ));
        };
        entry.expires_at = now.saturating_add(ttl);
        let updated = entry.clone();
        let op = store::put_op(NAMESPACE, RESERVATIONS_KEY, &reservations, res_ver)?;
        if store::cas_batch(host, vec![op]).await? {
            emit_updated(host).await?;
            return encode(&updated);
        }
    }
    Err(cas_conflict("renew"))
}

async fn release<H: Host>(host: &H, request: ReleaseHostReq) -> Result<Value, HostError> {
    for _ in 0..MAX_CAS_RETRIES {
        let now = host.now_secs();
        let (raw_res, res_ver) = load_reservations(host).await?;
        let prev_len = raw_res.len();
        let mut reservations = prune_expired(raw_res, now);
        let removed = reservations.remove(&request.reservation_id).is_some();
        if !removed && reservations.len() == prev_len {
            return Ok(Value::Null);
        }
        let op = store::put_op(NAMESPACE, RESERVATIONS_KEY, &reservations, res_ver)?;
        if store::cas_batch(host, vec![op]).await? {
            emit_updated(host).await?;
            return Ok(Value::Null);
        }
    }
    Err(cas_conflict("release"))
}

async fn list_reservations<H: Host>(host: &H) -> Result<Value, HostError> {
    let reservations = prune_expired(load_reservations(host).await?.0, host.now_secs())
        .into_values()
        .collect();
    encode(&ListReservationsRes { reservations })
}

async fn exec<H: Host>(host: &H, request: HostExecReq) -> Result<Value, HostError> {
    if request.argv.is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "exec argv must be non-empty",
        ));
    }
    let hosts = filtered_hosts(host).await?;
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
    host.call(&entry.service, "exec", encode(&request)?).await
}

fn select_host(hosts: &[ComputeHost], request: &ReserveHostReq) -> Result<String, HostError> {
    let require_agents = request.workload == ReserveWorkload::Agents;
    if let Some(requested_id) = request.host_id.as_deref() {
        let Some(entry) = hosts.iter().find(|h| h.id == requested_id) else {
            return Err(HostError::new(
                "host_unavailable",
                format!("compute host {requested_id} is not registered"),
            ));
        };
        if !entry.reachable || (require_agents && !entry.agents_enabled) {
            return Err(HostError::new(
                "host_unavailable",
                format!("compute host {requested_id} is unavailable for reservations"),
            ));
        }
        if entry.cpu_milli_free < request.cpu_milli || entry.memory_mb_free < request.memory_mb {
            return Err(HostError::new(
                "insufficient_capacity",
                format!("compute host {requested_id} lacks free capacity"),
            ));
        }
        return Ok(entry.id.clone());
    }
    let eligible: Vec<&ComputeHost> = hosts
        .iter()
        .filter(|h| {
            h.reachable
                && (!require_agents || h.agents_enabled)
                && h.cpu_milli_free >= request.cpu_milli
                && h.memory_mb_free >= request.memory_mb
        })
        .collect();
    if let Some(local) = eligible.iter().find(|h| h.id == LOCAL) {
        return Ok(local.id.clone());
    }
    eligible
        .into_iter()
        .max_by(|left, right| {
            left.memory_mb_free
                .cmp(&right.memory_mb_free)
                .then_with(|| left.cpu_milli_free.cmp(&right.cpu_milli_free))
                .then_with(|| right.id.cmp(&left.id))
        })
        .map(|h| h.id.clone())
        .ok_or_else(|| HostError::new("no_eligible_host", "no compute host has enough capacity"))
}

async fn effective_hosts<H: Host>(
    host: &H,
    reservations: &BTreeMap<String, HostReservation>,
) -> Result<Vec<ComputeHost>, HostError> {
    let mut reserved_cpu: BTreeMap<&str, u32> = BTreeMap::new();
    let mut reserved_mem: BTreeMap<&str, u64> = BTreeMap::new();
    for res in reservations.values() {
        let cpu = reserved_cpu.entry(res.host_id.as_str()).or_insert(0);
        *cpu = cpu.saturating_add(res.cpu_milli);
        let mem = reserved_mem.entry(res.host_id.as_str()).or_insert(0);
        *mem = mem.saturating_add(res.memory_mb);
    }
    let mut hosts: Vec<ComputeHost> = filtered_hosts(host)
        .await?
        .into_values()
        .map(|mut entry| {
            let used_cpu = reserved_cpu.get(entry.id.as_str()).copied().unwrap_or(0);
            let used_mem = reserved_mem.get(entry.id.as_str()).copied().unwrap_or(0);
            entry.cpu_milli_free = entry.cpu_milli_free.saturating_sub(used_cpu);
            entry.memory_mb_free = entry.memory_mb_free.saturating_sub(used_mem);
            entry
        })
        .collect();
    hosts.sort_by(order_host);
    Ok(hosts)
}

async fn filtered_hosts<H: Host>(host: &H) -> Result<BTreeMap<String, ComputeHost>, HostError> {
    let hosts = load_hosts(host).await?.0;
    let Some(active) = active_plugins(host).await else {
        return Ok(hosts);
    };
    Ok(hosts
        .into_iter()
        .filter(|(_, entry)| active.contains(&entry.plugin_id))
        .collect())
}

async fn load_hosts<H: Host>(
    host: &H,
) -> Result<(BTreeMap<String, ComputeHost>, u64), HostError> {
    let (value, version) = store::get_versioned(host, NAMESPACE, HOSTS_KEY).await?;
    Ok((value.unwrap_or_default(), version))
}

async fn load_reservations<H: Host>(
    host: &H,
) -> Result<(BTreeMap<String, HostReservation>, u64), HostError> {
    let (value, version) = store::get_versioned(host, NAMESPACE, RESERVATIONS_KEY).await?;
    Ok((value.unwrap_or_default(), version))
}

async fn load_overrides<H: Host>(host: &H) -> Result<(BTreeMap<String, bool>, u64), HostError> {
    let (value, version) = store::get_versioned(host, NAMESPACE, AGENTS_OVERRIDES_KEY).await?;
    Ok((value.unwrap_or_default(), version))
}

fn prune_expired(
    reservations: BTreeMap<String, HostReservation>,
    now: u64,
) -> BTreeMap<String, HostReservation> {
    reservations
        .into_iter()
        .filter(|(_, res)| res.expires_at > now)
        .collect()
}

fn resolve_ttl(ttl_secs: Option<u64>) -> Result<u64, HostError> {
    let ttl = ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if ttl == 0 {
        return Err(HostError::new(
            "invalid_request",
            "ttl_secs must be positive",
        ));
    }
    Ok(ttl)
}

#[derive(Deserialize)]
struct KernelStatusRes {
    plugins: Vec<PluginStatusEntry>,
}

#[derive(Deserialize)]
struct PluginStatusEntry {
    id: String,
    state: Value,
}

async fn active_plugins<H: Host>(host: &H) -> Option<BTreeSet<String>> {
    let status = host
        .call(services::KERNEL_CONTROL, "status", Value::Null)
        .await
        .ok()?;
    let status: KernelStatusRes = serde_json::from_value(status).ok()?;
    Some(
        status
            .plugins
            .into_iter()
            .filter(|entry| entry.state.as_str() == Some("Active"))
            .map(|entry| entry.id)
            .collect(),
    )
}

fn order_host(left: &ComputeHost, right: &ComputeHost) -> Ordering {
    match (left.id == LOCAL, right.id == LOCAL) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => left.id.cmp(&right.id),
    }
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED,
        json!({ "kind": "compute_hosts", "plugin_id": ID }),
    )
    .await
}

fn cas_conflict(method: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("compute-hosts.{method} exceeded CAS retry budget"),
    )
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
