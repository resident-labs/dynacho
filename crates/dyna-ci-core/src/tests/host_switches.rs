use crate::tests::harness::{Fixture, ready_host};
use crate::types::{
    BoxRecord, BoxSize, BoxSizeName, BoxState, EgressState, GIB, HostState, LifecycleBox,
    PendingReason, RUNNER_IMAGE, ServicePendingReason, ServiceRecord, ServiceState, box_size,
};

#[tokio::test]
async fn pool_skips_ci_off_host() {
    let f = Fixture::new(2);
    f.store.data.lock().unwrap().hosts[0].ci = false;
    assert_eq!(f.scale(1).await, 0);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    f.store.data.lock().unwrap().hosts[0].ci = true;
    assert_eq!(f.scale(1).await, 2);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);
}

#[tokio::test]
async fn exec_only_host_never_needs_ci_survey_or_cleanup() {
    let f = Fixture::new(1);
    let mut exec_host = ready_host("exec-only", 64 * GIB);
    exec_host.state = HostState::ExecOnly;
    exec_host.no_agents = true;
    let exec_only = f.add_host(exec_host);
    let normal = f.driver("pve");
    f.scale(1).await;
    assert_eq!(exec_only.state.lock().unwrap().list_calls, 0);
    assert_eq!(normal.state.lock().unwrap().runners.len(), 1);

    f.store.data.lock().unwrap().repos.clear();
    f.tick().await;
    assert_eq!(exec_only.state.lock().unwrap().list_calls, 0);
    assert!(normal.state.lock().unwrap().reclaimed);
    assert!(normal.state.lock().unwrap().runners.is_empty());
    f.tick().await;
    let calls = normal.state.lock().unwrap().list_calls;
    f.tick().await;
    assert_eq!(exec_only.state.lock().unwrap().list_calls, 0);
    assert_eq!(normal.state.lock().unwrap().list_calls, calls);
}

#[tokio::test]
async fn ci_off_lets_running_jobs_finish() {
    let f = Fixture::new(3);
    f.scale(1).await;
    let d = f.driver("pve");
    f.store.data.lock().unwrap().hosts[0].ci = false;
    assert_eq!(f.scale(3).await, 1);
    assert_eq!(d.state.lock().unwrap().runners.len(), 1);
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 1);
    f.tick().await;
    assert_eq!(d.state.lock().unwrap().runners.len(), 1);
    assert!(d.state.lock().unwrap().removed.is_empty());
    assert!(f.api.data.lock().unwrap().deleted.is_empty());
    assert_eq!(d.state.lock().unwrap().egress, EgressState::Current);
    d.state.lock().unwrap().runners.clear();
    f.tick().await;
    assert_eq!(d.state.lock().unwrap().egress, EgressState::Absent);
    let calls = d.state.lock().unwrap().list_calls;
    f.tick().await;
    f.scale(1).await;
    assert_eq!(d.state.lock().unwrap().list_calls, calls);
    f.stop().await;
}

#[tokio::test]
async fn agents_off_still_serves_ci_and_both_off_serves_nothing() {
    let f = Fixture::new(1);
    {
        let mut d = f.store.data.lock().unwrap();
        d.hosts[0].no_agents = true;
        d.hosts[0].rooms = vec!["elsewhere".to_owned()];
    }
    assert_eq!(f.scale(1).await, 1);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);

    let g = Fixture::new(1);
    {
        let mut d = g.store.data.lock().unwrap();
        d.hosts[0].no_agents = true;
        d.hosts[0].ci = false;
    }
    assert_eq!(g.scale(1).await, 0);
    assert!(g.driver("pve").state.lock().unwrap().runners.is_empty());
}

fn waiting_box(reason: PendingReason, host: &str, size: BoxSize, only: Vec<String>) -> LifecycleBox {
    LifecycleBox {
        record: BoxRecord {
            id: "b".to_owned(),
            room: "r2".to_owned(),
            host: host.to_owned(),
            image: if host.is_empty() {
                String::new()
            } else {
                "img".to_owned()
            },
            slice: String::new(),
            size,
            state: BoxState::Pending,
            reason,
            placed_at_secs: 0,
        },
        want_run: true,
        only,
    }
}

fn ready_box(id: &str, host: &str, cpus: i32, mem_bytes: i64) -> LifecycleBox {
    LifecycleBox {
        record: BoxRecord {
            id: id.to_owned(),
            room: "r2".to_owned(),
            host: host.to_owned(),
            image: "img".to_owned(),
            slice: String::new(),
            size: BoxSize {
                name: BoxSizeName::Agent,
                cpus,
                mem_bytes,
                pids: 1024,
            },
            state: BoxState::Ready,
            reason: PendingReason::None,
            placed_at_secs: 0,
        },
        want_run: true,
        only: Vec::new(),
    }
}

#[tokio::test]
async fn runner_skips_host_where_session_box_waits_for_room() {
    let small = box_size(BoxSizeName::Small);
    let huge = BoxSize {
        name: BoxSizeName::XLarge,
        cpus: 1000,
        mem_bytes: small.mem_bytes,
        pids: 1024,
    };
    let full = ready_box("full", "pve", 240, small.mem_bytes);
    let busy_arch = ready_box("busy", "arch", 248, small.mem_bytes);
    let big_wait = BoxSize {
        name: BoxSizeName::Large,
        cpus: 20,
        mem_bytes: small.mem_bytes,
        pids: 1024,
    };
    let cases = [
        ("cpu", vec![waiting_box(PendingReason::Cpu, "", small, vec![])], 0usize),
        ("mem", vec![waiting_box(PendingReason::Memory, "pve", small, vec![])], 0),
        ("disk", vec![waiting_box(PendingReason::Disk, "", small, vec![])], 1),
        ("huge", vec![waiting_box(PendingReason::Cpu, "", huge, vec![])], 1),
        ("rule", vec![waiting_box(PendingReason::Cpu, "", small, vec!["elsewhere".to_owned()])], 1),
        ("other", vec![full, busy_arch, waiting_box(PendingReason::Cpu, "", big_wait, vec![])], 1),
    ];
    for (name, boxes, on_pve) in cases {
        let f = Fixture::new(0);
        let mut arch_host = ready_host("arch", 32 * GIB);
        arch_host.cpus = 32;
        arch_host.rooms = vec!["elsewhere".to_owned()];
        let arch = f.add_host(arch_host);
        f.store.data.lock().unwrap().boxes = boxes;
        f.scale(1).await;
        assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), on_pve, "{name}");
        assert_eq!(arch.state.lock().unwrap().runners.len(), 1 - on_pve, "{name}");
    }
}

#[tokio::test]
async fn box_waiting_for_disk_reclaims_idle_build_folders() {
    let small = box_size(BoxSizeName::Small);
    for (image, want) in [("", true), (RUNNER_IMAGE, false)] {
        let f = Fixture::new(0);
        f.scale(1).await;
        assert!(!f.driver("pve").state.lock().unwrap().reclaimed);
        let mut row = waiting_box(PendingReason::Disk, "", small, vec![]);
        row.record.image = image.to_owned();
        f.store.data.lock().unwrap().boxes = vec![row];
        f.scale(1).await;
        assert_eq!(f.driver("pve").state.lock().unwrap().reclaimed, want);
    }
    let f = Fixture::new(0);
    f.scale(1).await;
    f.store.data.lock().unwrap().repos.clear();
    f.tick().await;
    assert!(f.driver("pve").state.lock().unwrap().reclaimed);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    f.driver("pve").state.lock().unwrap().reclaimed = false;
    f.tick().await;
    assert!(f.driver("pve").state.lock().unwrap().reclaimed);
    f.driver("pve").state.lock().unwrap().reclaimed = false;
    f.tick().await;
    assert!(!f.driver("pve").state.lock().unwrap().reclaimed);
}

#[tokio::test]
async fn turning_off_last_repo_reclaims_caches_when_offline_host_returns() {
    let f = Fixture::new(0);
    let mut offline = ready_host("offline", 32 * GIB);
    offline.state = HostState::Unreachable;
    let returning = f.add_host(offline);
    f.store.data.lock().unwrap().repos.clear();
    f.tick().await;
    assert!(!returning.state.lock().unwrap().reclaimed);
    assert!(f.driver("pve").state.lock().unwrap().reclaimed);
    f.driver("pve").state.lock().unwrap().reclaimed = false;
    f.tick().await;
    assert!(!f.driver("pve").state.lock().unwrap().reclaimed);
    f.store.data.lock().unwrap().hosts[1].state = HostState::Ready;
    f.tick().await;
    assert!(returning.state.lock().unwrap().reclaimed);
}

#[tokio::test]
async fn runner_skips_host_where_service_waits_for_room() {
    let mk_svc = |host: &str, only: Vec<String>| ServiceRecord {
        id: "svc_1".to_owned(),
        room: "r2".to_owned(),
        host: host.to_owned(),
        state: ServiceState::Pending,
        reason: ServicePendingReason::NoCpu,
        cpu_milli: 1000,
        mem_bytes: GIB,
        disk_bytes: 0,
        only,
    };
    let cases = [
        ("any", mk_svc("", vec![]), 0usize),
        ("pve", mk_svc("pve", vec![]), 0),
        ("arch", mk_svc("arch", vec![]), 1),
        ("other", mk_svc("", vec!["elsewhere".to_owned()]), 1),
    ];
    for (name, svc, on_pve) in cases {
        let f = Fixture::new(0);
        let mut arch_host = ready_host("arch", 32 * GIB);
        arch_host.cpus = 32;
        arch_host.rooms = vec!["elsewhere".to_owned()];
        let arch = f.add_host(arch_host);
        f.store.data.lock().unwrap().services = vec![svc];
        f.scale(1).await;
        assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), on_pve, "{name}");
        assert_eq!(arch.state.lock().unwrap().runners.len(), 1 - on_pve, "{name}");
    }
}
