use crate::types::{
    BoxRecord, BoxState, GIB, HostHealth, HostInfo, HostState, PendingReason, Placement,
    RUNNER_IMAGE, ServiceRecord, disk_request,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservationLoad {
    pub cpu: i32,
    pub runner_cpu: i32,
    pub held_cpu: i32,
    pub memory: i64,
    pub runner_memory: i64,
    pub held_memory: i64,
    pub cpu_budget: i64,
    pub memory_budget: i64,
    pub cpu_cap: i64,
    pub memory_cap: i64,
    pub runner_cpu_cap: i64,
    pub runner_memory_cap: i64,
    pub disk_free: i64,
    pub disk_needed: i64,
}

pub fn disk_floor(total: i64) -> i64 {
    (20 * GIB).max(total / 10)
}

pub fn disk_low(free: i64, floor: i64) -> bool {
    free < floor
}

pub fn holds_compute(b: &BoxRecord) -> bool {
    !matches!(
        b.state,
        BoxState::Stopped | BoxState::Pending | BoxState::Failed | BoxState::Deleted
    )
}

pub fn unmeasured_disk(h: &HostInfo, b: &BoxRecord) -> bool {
    if matches!(b.state, BoxState::Failed | BoxState::Deleted) {
        return false;
    }
    let pending_no_image = b.state == BoxState::Pending && b.image.is_empty();
    let non_pending_no_image = b.state != BoxState::Pending && b.image.is_empty();
    non_pending_no_image || (b.placed_at_secs >= h.checked_at_secs && !pending_no_image)
}

pub fn runner_hosts(hosts: &[HostInfo]) -> Vec<HostInfo> {
    hosts
        .iter()
        .filter(|h| h.state == HostState::Ready && h.health != HostHealth::Degraded && h.ci)
        .cloned()
        .map(|mut h| {
            h.rooms.clear();
            h.no_agents = false;
            h
        })
        .collect()
}

pub fn reservations(h: &HostInfo, boxes: &[BoxRecord], request: &BoxRecord) -> ReservationLoad {
    let (cpu, runner_cpu, memory, runner_memory, disk) = host_load(h, boxes, &request.id);
    let (service_cpu, service_mem, service_disk) = h.service_load();
    let cpu_budget = i64::from(h.cpus) * 1000 - service_cpu;
    let memory_budget = h.mem_bytes - service_mem;
    let ci_scale = i64::from(h.ci_scale.max(1));
    let scale = if request.image == RUNNER_IMAGE {
        4i64.max(2 * ci_scale)
    } else {
        4
    };
    let mut load = ReservationLoad {
        cpu,
        runner_cpu,
        held_cpu: cpu,
        memory,
        runner_memory,
        held_memory: memory,
        cpu_budget,
        memory_budget,
        cpu_cap: scale * cpu_budget,
        memory_cap: 4 * memory_budget,
        runner_cpu_cap: 2 * ci_scale * cpu_budget,
        runner_memory_cap: ci_scale * memory_budget,
        disk_free: disk - service_disk,
        disk_needed: disk_request(request.size.name),
    };
    if let Some(b) = boxes.iter().find(|b| b.id == request.id && !b.host.is_empty()) {
        if !b.image.is_empty() && request.image != RUNNER_IMAGE {
            load.held_cpu -= runner_cpu;
            load.held_memory -= runner_memory;
        }
        if !(b.state == BoxState::Pending && b.image.is_empty()) {
            load.disk_needed = if b.placed_at_secs >= h.checked_at_secs {
                disk_request(b.size.name)
            } else {
                0
            };
        }
    }
    load
}

pub fn admit(
    hosts: &[HostInfo],
    boxes: &[BoxRecord],
    request: &BoxRecord,
    only: &[String],
) -> Placement {
    if disk_request(request.size.name) == 0 {
        return Placement {
            host: String::new(),
            reason: PendingReason::InvalidSize,
        };
    }
    let existing = boxes.iter().find(|b| b.id == request.id && !b.host.is_empty());
    let mut reason = PendingReason::NoReadyHost;
    let mut chosen = String::new();
    let mut best = f64::NEG_INFINITY;
    for h in hosts {
        match evaluate_host(h, boxes, request, existing, only) {
            Ok(headroom) => {
                if chosen.is_empty() || headroom > best || (headroom == best && h.name < chosen) {
                    chosen = h.name.clone();
                    best = headroom;
                }
            }
            Err(r) => {
                if r != PendingReason::NoReadyHost
                    && (r != PendingReason::RoomHost || reason == PendingReason::NoReadyHost)
                {
                    reason = r;
                }
            }
        }
    }
    if chosen.is_empty() {
        Placement {
            host: String::new(),
            reason,
        }
    } else {
        Placement {
            host: chosen,
            reason: PendingReason::None,
        }
    }
}

pub fn admit_runner(
    hosts: &[HostInfo],
    ready: &[HostInfo],
    boxes: &[BoxRecord],
    request: &BoxRecord,
    only: &[String],
) -> Placement {
    let idle_ready = filter_idle(ready, boxes, request);
    let idle_all = filter_idle(hosts, boxes, request);
    for candidates in [&idle_ready, &idle_all] {
        let p = admit(candidates, boxes, request, only);
        if !p.host.is_empty() {
            return p;
        }
    }
    let mut placement = Placement {
        host: String::new(),
        reason: PendingReason::NoReadyHost,
    };
    for candidates in [ready, hosts] {
        placement = admit(candidates, boxes, request, only);
        if !placement.host.is_empty() {
            return placement;
        }
    }
    placement
}

pub fn admit_service(hosts: &[HostInfo], boxes: &[BoxRecord], svc: &ServiceRecord) -> Placement {
    for h in hosts {
        if h.state != HostState::Ready
            || h.health == HostHealth::Degraded
            || h.no_agents
            || !h.serves_room(&svc.room)
            || !takes(h, "", &svc.only)
        {
            continue;
        }
        if h.mem_used >= h.mem_bytes - h.mem_bytes / 5 {
            continue;
        }
        let (cpu, _, mem, _, disk) = host_load(h, boxes, "");
        let (svc_cpu, svc_mem, svc_disk) = h.service_load();
        let cpu_ok = i64::from(cpu) * 1000 + svc_cpu + svc.cpu_milli <= 4 * i64::from(h.cpus) * 1000;
        let mem_ok = mem + svc_mem + svc.mem_bytes <= 4 * h.mem_bytes;
        let disk_ok = disk - svc_disk - svc.disk_bytes >= h.disk_floor;
        if cpu_ok && mem_ok && disk_ok {
            return Placement {
                host: h.name.clone(),
                reason: PendingReason::None,
            };
        }
    }
    Placement {
        host: String::new(),
        reason: PendingReason::NoReadyHost,
    }
}

fn evaluate_host(
    h: &HostInfo,
    boxes: &[BoxRecord],
    request: &BoxRecord,
    existing: Option<&BoxRecord>,
    only: &[String],
) -> Result<f64, PendingReason> {
    if !host_accepts_base(h, request, existing) {
        return Err(PendingReason::NoReadyHost);
    }
    if !h.serves_room(&request.room)
        || h.agents_off_for(existing)
        || (existing.is_none() && !takes(h, &request.id, only))
    {
        return Err(PendingReason::RoomHost);
    }
    if h.mem_used >= h.mem_bytes - h.mem_bytes / 5 {
        return Err(PendingReason::Memory);
    }
    let load = reservations(h, boxes, request);
    let is_runner = request.image == RUNNER_IMAGE;
    if i64::from(load.held_cpu + request.size.cpus) * 1000 > load.cpu_cap
        || (is_runner && i64::from(load.runner_cpu + request.size.cpus) * 1000 > load.runner_cpu_cap)
    {
        return Err(PendingReason::Cpu);
    }
    if load.held_memory + request.size.mem_bytes > load.memory_cap
        || (is_runner && load.runner_memory + request.size.mem_bytes > load.runner_memory_cap)
    {
        return Err(PendingReason::Memory);
    }
    if load.disk_free - load.disk_needed < h.disk_floor {
        return Err(PendingReason::Disk);
    }
    Ok(compute_headroom(h, &load, request))
}

fn host_accepts_base(
    h: &HostInfo,
    request: &BoxRecord,
    existing: Option<&BoxRecord>,
) -> bool {
    if h.state != HostState::Ready {
        return false;
    }
    if h.health == HostHealth::Degraded && existing.is_none_or(|b| b.image.is_empty()) {
        return false;
    }
    if existing.is_some_and(|b| h.name != b.host) {
        return false;
    }
    let blocked_by_problem = !h.problem.is_empty()
        && request.image != RUNNER_IMAGE
        && existing.is_none_or(|b| b.state == BoxState::Pending && b.image.is_empty());
    !blocked_by_problem
}

fn compute_headroom(h: &HostInfo, load: &ReservationLoad, request: &BoxRecord) -> f64 {
    if request.image == RUNNER_IMAGE {
        return (runner_idle_cores(h, load.runner_cpu) - f64::from(request.size.cpus))
            / f64::from(h.cpus);
    }
    let cpu_free = (4 * load.cpu_budget - i64::from(load.cpu + request.size.cpus) * 1000) as f64
        / (4 * load.cpu_budget) as f64;
    let mem_free = (4 * load.memory_budget - load.memory - request.size.mem_bytes) as f64
        / (4 * load.memory_budget) as f64;
    cpu_free.min(mem_free)
}

fn takes(h: &HostInfo, id: &str, only: &[String]) -> bool {
    if !h.assigned_box.is_empty() {
        return h.assigned_box == id;
    }
    if !h.pool.is_empty() {
        return only.is_empty() || only.iter().any(|o| o == &h.pool);
    }
    only.is_empty() || only.iter().any(|o| o == &h.name)
}

fn host_load(h: &HostInfo, boxes: &[BoxRecord], exclude_id: &str) -> (i32, i32, i64, i64, i64) {
    let mut cpu = 0i32;
    let mut runner_cpu = 0i32;
    let mut mem = 0i64;
    let mut runner_mem = 0i64;
    let mut disk = h.disk_bytes;
    for b in boxes {
        if b.host != h.name || b.id == exclude_id {
            continue;
        }
        if holds_compute(b) {
            cpu += b.size.cpus;
            mem += b.size.mem_bytes;
            if b.image == RUNNER_IMAGE {
                runner_cpu += b.size.cpus;
                runner_mem += b.size.mem_bytes;
            }
        }
        if unmeasured_disk(h, b) {
            disk -= disk_request(b.size.name);
        }
    }
    (cpu, runner_cpu, mem, runner_mem, disk)
}

fn runner_idle_cores(h: &HostInfo, runner_cpu: i32) -> f64 {
    let half = f64::from(runner_cpu) / 2.0;
    let used = match h.cpu_used {
        Some(measured) => half.max(measured),
        None => half,
    };
    f64::from(h.cpus) - used
}

fn filter_idle(hosts: &[HostInfo], boxes: &[BoxRecord], request: &BoxRecord) -> Vec<HostInfo> {
    hosts
        .iter()
        .filter(|h| {
            if h.cpu_used.is_none() {
                return false;
            }
            let (_, runner_cpu, _, _, _) = host_load(h, boxes, &request.id);
            runner_idle_cores(h, runner_cpu) >= f64::from(request.size.cpus)
        })
        .cloned()
        .collect()
}
