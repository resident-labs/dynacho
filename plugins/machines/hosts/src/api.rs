use std::cmp::Ordering;
use std::collections::BTreeMap;

use dyna_compute_hosts_contracts::{
    ComputeHost, HostReservation, ListComputeHostsRes, ListReservationsRes, ReleaseHostReq,
    RenewHostReq, ReserveHostReq, ReserveWorkload, SetHostAgentsReq,
};
use serde_json::{Value, json};

use crate::forward;
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::manifest::{
    AGENTS_OVERRIDES_KEY, HOSTS_KEY, ID, LOCAL_ID, NAMESPACE, RESERVATIONS_KEY,
};
use crate::ssh::{self, EnableLocalReq, RefreshReq};
use crate::store;
use crate::ui;

const DEFAULT_TTL_SECS: u64 = 300;
const CHANGING_METHODS: [&str; 8] = [
    "add_host",
    "add_local",
    "enable_local",
    "remove_host",
    "refresh",
    "set_agents",
    "reserve",
    "release",
];

pub(crate) async fn mount<H: Host>(host: &H, gate: &Gate) -> Result<(), HostError> {
    ssh::mount(host, gate).await?;
    ui::register_provider(host).await;
    forward::schedule_sweep(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) {
    forward::cancel_sweep(host).await;
    ui::unregister_provider(host).await;
}

pub(crate) async fn on_event<H: Host>(host: &H, gate: &Gate, topic: &str) {
    forward::on_event(host, gate, topic).await;
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    gate: &Gate,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let output = route(host, gate, service, method, input).await;
    if output.is_ok() && CHANGING_METHODS.contains(&method) {
        ui::emit_updated(host).await;
    }
    output
}

async fn route<H: Host>(
    host: &H,
    gate: &Gate,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != dyna_compute_hosts_contracts::COMPUTE_HOSTS {
        return Err(unknown(service, method));
    }
    match method {
        "add_host" | "add_local" | "enable_local" | "remove_host" | "list_configs" | "refresh"
        | "exec" => route_ssh(host, gate, method, input).await,
        "forward_open" => forward::open(host, gate, decode(input)?).await,
        "forward_renew" => forward::renew(host, gate, decode(input)?).await,
        "forward_check" => forward::check(host, gate, decode(input)?).await,
        "forward_close" => forward::close(host, gate, decode(input)?).await,
        "list" => list(host).await,
        "set_agents" => set_agents(host, gate, decode(input)?).await,
        "reserve" => reserve(host, gate, decode(input)?).await,
        "renew" => renew(host, gate, decode(input)?).await,
        "release" => release(host, gate, decode(input)?).await,
        "list_reservations" => list_reservations(host).await,
        "render_ui" => encode(&ui::render_ui(host, decode(input)?).await?),
        _ => Err(unknown(dyna_compute_hosts_contracts::COMPUTE_HOSTS, method)),
    }
}

async fn route_ssh<H: Host>(
    host: &H,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "add_host" => ssh::add_host(host, gate, decode(input)?).await,
        "add_local" => ssh::enable_local(host, gate, EnableLocalReq { enabled: true }).await,
        "enable_local" => {
            let req = if input.is_null() {
                EnableLocalReq { enabled: true }
            } else {
                decode(input)?
            };
            ssh::enable_local(host, gate, req).await
        }
        "remove_host" => ssh::remove_host(host, gate, decode(input)?).await,
        "list_configs" => ssh::list_configs(host).await,
        "refresh" => {
            let req = if input.is_null() {
                RefreshReq::default()
            } else {
                decode(input)?
            };
            ssh::refresh(host, gate, req).await
        }
        "exec" => ssh::exec(host, decode(input)?).await,
        _ => Err(unknown(dyna_compute_hosts_contracts::COMPUTE_HOSTS, method)),
    }
}

async fn list<H: Host>(host: &H) -> Result<Value, HostError> {
    let reservations = live_reservations(host).await?;
    let hosts = effective_hosts(host, &reservations).await?;
    encode(&ListComputeHostsRes { hosts })
}

async fn set_agents<H: Host>(
    host: &H,
    gate: &Gate,
    request: SetHostAgentsReq,
) -> Result<Value, HostError> {
    {
        let _hold = gate.hold().await;
        let mut hosts = load_hosts(host).await?;
        let Some(entry) = hosts.get_mut(&request.host_id) else {
            return Err(HostError::new(
                "host_not_found",
                format!("compute host {} not found", request.host_id),
            ));
        };
        entry.agents_enabled = request.enabled;
        let mut overrides = load_overrides(host).await?;
        overrides.insert(request.host_id.clone(), request.enabled);
        store::put(host, NAMESPACE, AGENTS_OVERRIDES_KEY, &overrides).await?;
        store::put(host, NAMESPACE, HOSTS_KEY, &hosts).await?;
    }
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn reserve<H: Host>(
    host: &H,
    gate: &Gate,
    request: ReserveHostReq,
) -> Result<Value, HostError> {
    if request.reservation_id.trim().is_empty() || request.cpu_milli == 0 || request.memory_mb == 0
    {
        return Err(HostError::new(
            "invalid_request",
            "reservation_id must be non-empty and cpu_milli/memory_mb must be positive",
        ));
    }
    let ttl = resolve_ttl(request.ttl_secs)?;
    let reservation = {
        let _hold = gate.hold().await;
        let now = host.now_secs();
        let mut reservations = prune_expired(load_reservations(host).await?, now);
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
        store::put(host, NAMESPACE, RESERVATIONS_KEY, &reservations).await?;
        reservation
    };
    encode(&reservation)
}

async fn renew<H: Host>(
    host: &H,
    gate: &Gate,
    request: RenewHostReq,
) -> Result<Value, HostError> {
    if request.reservation_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "reservation_id must be non-empty",
        ));
    }
    let ttl = resolve_ttl(request.ttl_secs)?;
    let updated = {
        let _hold = gate.hold().await;
        let now = host.now_secs();
        let mut reservations = prune_expired(load_reservations(host).await?, now);
        let Some(entry) = reservations.get_mut(&request.reservation_id) else {
            return Err(HostError::new(
                "reservation_not_found",
                format!("reservation {} not found or expired", request.reservation_id),
            ));
        };
        entry.expires_at = now.saturating_add(ttl);
        let updated = entry.clone();
        store::put(host, NAMESPACE, RESERVATIONS_KEY, &reservations).await?;
        updated
    };
    encode(&updated)
}

async fn release<H: Host>(
    host: &H,
    gate: &Gate,
    request: ReleaseHostReq,
) -> Result<Value, HostError> {
    {
        let _hold = gate.hold().await;
        let now = host.now_secs();
        let raw_res = load_reservations(host).await?;
        let prev_len = raw_res.len();
        let mut reservations = prune_expired(raw_res, now);
        let removed = reservations.remove(&request.reservation_id).is_some();
        if !removed && reservations.len() == prev_len {
            return Ok(Value::Null);
        }
        store::put(host, NAMESPACE, RESERVATIONS_KEY, &reservations).await?;
    }
    Ok(Value::Null)
}

pub(crate) async fn live_reservations<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, HostReservation>, HostError> {
    Ok(prune_expired(
        load_reservations(host).await?,
        host.now_secs(),
    ))
}

async fn list_reservations<H: Host>(host: &H) -> Result<Value, HostError> {
    let reservations = live_reservations(host).await?.into_values().collect();
    encode(&ListReservationsRes { reservations })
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
    if let Some(local) = eligible.iter().find(|h| h.id == LOCAL_ID) {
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

pub(crate) async fn effective_hosts<H: Host>(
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
    let mut hosts: Vec<ComputeHost> = load_hosts(host)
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

pub(crate) async fn load_hosts<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, ComputeHost>, HostError> {
    Ok(store::get(host, NAMESPACE, HOSTS_KEY).await?.unwrap_or_default())
}

async fn load_reservations<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, HostReservation>, HostError> {
    Ok(store::get(host, NAMESPACE, RESERVATIONS_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn load_overrides<H: Host>(host: &H) -> Result<BTreeMap<String, bool>, HostError> {
    Ok(store::get(host, NAMESPACE, AGENTS_OVERRIDES_KEY)
        .await?
        .unwrap_or_default())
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

fn order_host(left: &ComputeHost, right: &ComputeHost) -> Ordering {
    match (left.id == LOCAL_ID, right.id == LOCAL_ID) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => left.id.cmp(&right.id),
    }
}

pub(crate) async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED,
        json!({ "kind": "compute_hosts", "plugin_id": ID }),
    )
    .await
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
