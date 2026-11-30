use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::pool::{LEASE_EVERY_SECS, LEASE_FOR_SECS, Pool, REAP_EVERY_SECS};
use crate::pool_build::RETRY_AFTER_SECS;
use crate::tests::harness::{Fixture, REPO, ready_host};
use crate::traits::{CiError, CiStore, Clock, GitHubApi, HostProvider, ScalesetClient};
use crate::types::{
    BoxRecord, BoxSize, BoxSizeName, BoxState, CiRepo, EgressState, GIB, HostState, LifecycleBox,
    PendingReason, RUNNER_SLOTS, Registration, Runner, SIZES, box_size, set_name,
};

#[tokio::test]
async fn runners_follow_assigned_jobs_up_to_the_bound() {
    let f = Fixture::new(2);
    assert_eq!(f.scale(0).await, 2);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
    f.scale(1).await;
    {
        let pve = f.driver("pve");
        let st = pve.state.lock().unwrap();
        assert_eq!(st.runners.len(), 1);
        assert_eq!(st.egress, EgressState::Current);
        assert_eq!(st.builds, 1);
        let spec = &st.specs[0];
        assert_eq!(spec.config, "jit-secret");
        assert_eq!(spec.repo, REPO);
        assert_eq!(spec.size.name, BoxSizeName::Large);
        assert!(spec.name.starts_with("dyna-ci-pve-"));
    }
    f.scale(1).await;
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 1);
    f.scale(5).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 2);
    assert_eq!(f.driver("pve").state.lock().unwrap().builds, 1);
}

#[tokio::test]
async fn without_a_bound_admission_decides() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].mem_bytes = 256 * GIB;
    assert_eq!(f.scale(20).await, 16);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 16);
}

#[tokio::test]
async fn finished_runner_leaves_and_next_job_gets_new_one() {
    let f = Fixture::new(1);
    f.scale(1).await;
    f.driver("pve").state.lock().unwrap().runners.clear();
    f.scale(0).await;
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 1);
    f.scale(1).await;
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 2);
}

#[tokio::test]
async fn admission_spills_to_next_host_when_one_is_full() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].cpus = 4;
    let mut big_host = ready_host("big", 128 * GIB);
    big_host.cpus = 4;
    let big = f.add_host(big_host);
    f.scale(1).await;
    assert_eq!(big.state.lock().unwrap().runners.len(), 1);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    f.scale(2).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);
}

#[tokio::test]
async fn tick_restores_proxy_a_running_job_needs() {
    let f = Fixture::new(1);
    f.scale(1).await;
    f.driver("pve").state.lock().unwrap().egress = EgressState::Stopped;
    f.tick().await;
    assert_eq!(
        f.driver("pve").state.lock().unwrap().egress,
        EgressState::Current
    );
    f.stop().await;
}

#[tokio::test]
async fn stale_proxy_is_replaced_on_start_and_removed_when_idle() {
    let f = Fixture::new(2);
    f.driver("pve").state.lock().unwrap().egress = EgressState::Stale;
    f.scale(1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().egress, EgressState::Current);
    assert_eq!(f.driver("pve").state.lock().unwrap().egress_ensured, 1);
    f.scale(2).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().egress_ensured, 1);
    f.stop().await;

    for state in [EgressState::Stale, EgressState::Stopped] {
        let g = Fixture::new(1);
        g.driver("pve").state.lock().unwrap().egress = state;
        g.tick().await;
        let drv = g.driver("pve");
        {
            let st = drv.state.lock().unwrap();
            assert_eq!(st.egress, EgressState::Absent);
            assert_eq!(st.egress_removed, 1);
            assert_eq!(st.egress_ensured, 0);
        }
        g.stop().await;
    }

    let h = Fixture::new(1);
    h.store.data.lock().unwrap().hosts[0].ci = false;
    h.driver("pve").state.lock().unwrap().egress = EgressState::Stale;
    h.tick().await;
    assert_eq!(h.driver("pve").state.lock().unwrap().egress, EgressState::Absent);
    h.stop().await;

    let r = Fixture::new(2);
    {
        let rd = r.driver("pve");
        let mut st = rd.state.lock().unwrap();
        st.runners.push(Runner {
            name: "dyna-ci-pve-working".to_owned(),
            repo: REPO.to_owned(),
            id: 7,
            slot: 0,
            size: box_size(BoxSizeName::Large),
            running: true,
        });
        st.egress = EgressState::Stale;
    }
    r.tick().await;
    assert_eq!(r.driver("pve").state.lock().unwrap().egress, EgressState::Stale);
    r.scale(2).await;
    assert_eq!(r.driver("pve").state.lock().unwrap().runners.len(), 2);
    assert_eq!(r.driver("pve").state.lock().unwrap().egress, EgressState::Stale);
    r.driver("pve").state.lock().unwrap().runners.clear();
    r.tick().await;
    assert_eq!(r.driver("pve").state.lock().unwrap().egress, EgressState::Absent);
    r.stop().await;
}

#[tokio::test]
async fn idle_host_gets_no_proxy_until_job_needs_it() {
    let f = Fixture::new(1);
    f.tick().await;
    assert_eq!(
        f.driver("pve").state.lock().unwrap().egress,
        EgressState::Absent
    );
    f.stop().await;
}

#[tokio::test]
async fn each_runner_gets_its_own_slot_and_finished_one_frees_it() {
    let f = Fixture::new(3);
    f.scale(3).await;
    let d = f.driver("pve");
    {
        let st = d.state.lock().unwrap();
        let slots: Vec<usize> = st.specs.iter().map(|s| s.slot).collect();
        assert_eq!(slots, vec![0, 1, 2]);
    }
    d.state.lock().unwrap().runners.retain(|r| r.slot != 1);
    f.scale(3).await;
    assert_eq!(d.state.lock().unwrap().specs[3].slot, 1);
}

#[tokio::test]
async fn another_repositorys_runner_holds_its_slot() {
    let f = Fixture::new(1);
    f.driver("pve").state.lock().unwrap().runners.push(Runner {
        name: "dyna-ci-pve-other".to_owned(),
        repo: "owner/other".to_owned(),
        id: 9,
        slot: 0,
        size: box_size(BoxSizeName::Medium),
        running: true,
    });
    f.store.data.lock().unwrap().repos.push(CiRepo {
        repo: "owner/other".to_owned(),
        room: "room".to_owned(),
        max: 0,
        only: Vec::new(),
    });
    f.scale(1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().specs[0].slot, 1);
}

#[tokio::test]
async fn host_with_every_slot_in_use_starts_no_runner() {
    let f = Fixture::new(0);
    {
        let mut d = f.store.data.lock().unwrap();
        d.hosts[0].cpus = 128;
        d.hosts[0].mem_bytes = 256 * GIB;
    }
    assert_eq!(f.scale(RUNNER_SLOTS + 1).await, RUNNER_SLOTS);
    assert_eq!(
        f.driver("pve").state.lock().unwrap().runners.len(),
        RUNNER_SLOTS
    );
}

#[tokio::test]
async fn below_disk_floor_capacity_falls_to_what_is_running() {
    let f = Fixture::new(3);
    f.driver("pve").state.lock().unwrap().runners.push(Runner {
        name: "dyna-ci-pve-working".to_owned(),
        repo: REPO.to_owned(),
        id: 7,
        slot: 0,
        size: box_size(BoxSizeName::Large),
        running: true,
    });
    f.store.data.lock().unwrap().hosts[0].disk_bytes = 20 * GIB + 40 * GIB - 1;
    assert_eq!(f.scale(3).await, 1);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
    assert_eq!(f.driver("pve").state.lock().unwrap().builds, 0);
    f.store.data.lock().unwrap().hosts[0].disk_bytes = 20 * GIB + 40 * GIB;
    assert_eq!(f.scale(3).await, 3);
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 2);
}

#[tokio::test]
async fn host_memory_pressure_stops_new_runners() {
    let f = Fixture::new(2);
    f.telemetry
        .memory
        .lock()
        .unwrap()
        .insert("pve".to_owned(), 60 * GIB);
    assert_eq!(f.scale(1).await, 0);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
}

#[tokio::test]
async fn session_boxes_count_against_ci_placement() {
    let f = Fixture::new(5);
    let large = box_size(BoxSizeName::Large);
    f.store.data.lock().unwrap().boxes.push(LifecycleBox {
        record: BoxRecord {
            id: "b".to_owned(),
            room: "room".to_owned(),
            host: "pve".to_owned(),
            image: "image".to_owned(),
            slice: String::new(),
            size: BoxSize {
                name: BoxSizeName::Large,
                cpus: 252,
                mem_bytes: large.mem_bytes,
                pids: 1024,
            },
            state: BoxState::Ready,
            reason: PendingReason::None,
            placed_at_secs: 0,
        },
        want_run: true,
        only: Vec::new(),
    });
    f.scale(5).await;
    assert!(f.sets.data.lock().unwrap().names.is_empty());
}

#[tokio::test]
async fn host_dropping_out_reaps_its_idle_runners() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].disk_bytes = 0;
    let laptop = f.add_host(ready_host("laptop", 256 * GIB));
    f.scale(2).await;
    assert_eq!(laptop.state.lock().unwrap().runners.len(), 2);
    let (idle, busy) = {
        let st = laptop.state.lock().unwrap();
        (st.runners[0].clone(), st.runners[1].clone())
    };
    f.tick().await;

    f.store.data.lock().unwrap().hosts[1].state = HostState::Unreachable;
    assert_eq!(f.scale(0).await, 0);
    f.clock.advance(REAP_EVERY_SECS);
    f.api.data.lock().unwrap().list = vec![
        Registration {
            id: idle.id,
            name: idle.name,
            status: "offline".to_owned(),
            busy: false,
        },
        Registration {
            id: busy.id,
            name: busy.name,
            status: "offline".to_owned(),
            busy: true,
        },
    ];
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().deleted, vec![idle.id]);
    assert!(laptop.state.lock().unwrap().removed.is_empty());

    f.store.data.lock().unwrap().hosts[1].state = HostState::Ready;
    laptop.state.lock().unwrap().runners.remove(0);
    assert_eq!(f.scale(1).await, 16);
    assert_eq!(laptop.state.lock().unwrap().runners.len(), 1);
    f.stop().await;
}

#[tokio::test]
async fn host_that_stops_answering_is_skipped_for_others() {
    let f = Fixture::new(0);
    let laptop = f.add_host(ready_host("laptop", 128 * GIB));
    laptop.state.lock().unwrap().list_err = Some(CiError::Other("ssh failed".to_owned()));
    f.scale(1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);
}

#[tokio::test]
async fn failed_start_deletes_registration_and_tries_another_host() {
    let f = Fixture::new(0);
    let big = f.add_host(ready_host("big", 128 * GIB));
    big.state.lock().unwrap().start_err = Some(CiError::Other("podman failed".to_owned()));
    f.scale(1).await;
    assert_eq!(f.api.data.lock().unwrap().deleted, vec![1]);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);

    f.driver("pve").state.lock().unwrap().runners.clear();
    f.scale(1).await;
    assert_eq!(big.state.lock().unwrap().specs.len(), 1);

    big.state.lock().unwrap().start_err = None;
    f.driver("pve").state.lock().unwrap().runners.clear();
    f.clock.advance(RETRY_AFTER_SECS);
    f.pool
        .mu
        .lock()
        .await
        .images
        .remove(&("pve".to_owned(), String::new()));
    f.scale(1).await;
    assert_eq!(big.state.lock().unwrap().runners.len(), 1);
    assert_eq!(big.state.lock().unwrap().builds, 2);
}

#[tokio::test]
async fn failed_jit_starts_nothing_and_keeps_listener() {
    let f = Fixture::new(1);
    f.sets.data.lock().unwrap().jit_err = Some(CiError::Other("service unavailable".to_owned()));
    assert_eq!(f.scale(1).await, 1);
    assert!(f.driver("pve").state.lock().unwrap().specs.is_empty());
}

#[tokio::test]
async fn each_listener_restarts_after_failure() {
    let f = Fixture::new(1);
    f.sets.data.lock().unwrap().listen_err = Some(CiError::Other("session conflict".to_owned()));
    f.tick().await;
    sleep(Duration::from_millis(20)).await;
    f.sets.data.lock().unwrap().listen_err = None;
    let err = f.pool.tick().await.unwrap_err().to_string();
    assert!(err.contains("session conflict"), "{err}");
    f.pool.wait_builds().await;
    f.tick().await;
    f.tick().await;
    sleep(Duration::from_millis(20)).await;
    let listening = f.sets.data.lock().unwrap().listening.clone();
    for size in SIZES {
        let starts = listening
            .get(&format!("{REPO} {}", set_name(size)))
            .copied()
            .unwrap_or(0);
        assert!(starts <= 2, "{size:?} started {starts} listeners");
    }
    f.stop().await;
}

#[tokio::test]
async fn turning_off_removes_runners_and_every_scale_set_then_goes_quiet() {
    let f = Fixture::new(2);
    f.tick().await;
    f.scale(2).await;
    f.store.data.lock().unwrap().repos.clear();
    f.tick().await;
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    assert_eq!(f.api.data.lock().unwrap().deleted, vec![1, 2]);
    assert_eq!(
        f.driver("pve").state.lock().unwrap().egress,
        EgressState::Absent
    );
    sleep(Duration::from_millis(20)).await;
    f.tick().await;
    let mut deleted = f.sets.data.lock().unwrap().deleted.clone();
    deleted.sort();
    assert_eq!(
        deleted,
        vec![
            "owner/repo dyna-large",
            "owner/repo dyna-medium",
            "owner/repo dyna-small",
            "owner/repo dyna-xlarge",
        ]
    );
    f.driver("pve").state.lock().unwrap().list_err =
        Some(CiError::Other("quiet pool must not touch host".to_owned()));
    f.tick().await;
    f.stop().await;
}

#[tokio::test]
async fn listener_that_failed_as_repo_left_still_deletes_set() {
    let f = Fixture::new(1);
    f.sets.data.lock().unwrap().listen_err = Some(CiError::Other("session lost".to_owned()));
    f.tick().await;
    sleep(Duration::from_millis(20)).await;
    f.store.data.lock().unwrap().repos.clear();
    f.tick().await;
    assert_eq!(f.sets.data.lock().unwrap().deleted.len(), SIZES.len());
}

#[tokio::test]
async fn tick_gives_up_on_host_that_hangs() {
    let mut f = Fixture::new(1);
    f.pool = Arc::new(f.pool.clone_with_limits(None, Some(Duration::from_millis(30))));
    f.driver("pve").state.lock().unwrap().hang_list = true;
    let start = Instant::now();
    let err = f.pool.tick().await.unwrap_err().to_string();
    assert!(err.contains("deadline exceeded"), "{err}");
    assert!(start.elapsed() < Duration::from_millis(500));
    f.stop().await;
}

#[tokio::test]
async fn hung_host_does_not_stall_lease_or_scaling() {
    let mut f = Fixture::new(2);
    f.pool = Arc::new(f.pool.clone_with_limits(None, Some(Duration::from_millis(50))));
    let hung1 = f.add_host(ready_host("hung1", 64 * GIB));
    hung1.state.lock().unwrap().hang_list = true;
    let hung2 = f.add_host(ready_host("hung2", 64 * GIB));
    hung2.state.lock().unwrap().hang_list = true;

    let start = Instant::now();
    let err = f.pool.tick().await.unwrap_err().to_string();
    assert!(err.contains("hung1") && err.contains("hung2"), "{err}");
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(
        f.api.data.lock().unwrap().leases,
        vec![f.clock.now() + LEASE_FOR_SECS]
    );
    f.pool.wait_builds().await;

    let scale_start = Instant::now();
    let cap = f.scale(1).await;
    assert!(scale_start.elapsed() < Duration::from_millis(500));
    assert!(cap >= 1);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);
    f.stop().await;
}

#[tokio::test]
async fn turning_off_while_host_is_down_keeps_looking() {
    let f = Fixture::new(1);
    f.scale(1).await;
    f.store.data.lock().unwrap().repos.clear();
    f.driver("pve").state.lock().unwrap().list_err = Some(CiError::Other("ssh failed".to_owned()));
    assert!(f.pool.tick().await.is_err());
    f.driver("pve").state.lock().unwrap().list_err = None;
    f.tick().await;
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    f.stop().await;
}

#[tokio::test]
async fn restart_adopts_working_runners_and_reaps_the_rest() {
    let f = Fixture::new(2);
    let large = box_size(BoxSizeName::Large);
    {
        let pve = f.driver("pve");
        let mut st = pve.state.lock().unwrap();
        st.runners = vec![
            Runner {
                name: "dyna-ci-pve-working".to_owned(),
                repo: REPO.to_owned(),
                id: 7,
                slot: 0,
                size: large,
                running: true,
            },
            Runner {
                name: "dyna-ci-pve-dead".to_owned(),
                repo: REPO.to_owned(),
                id: 8,
                slot: 1,
                size: large,
                running: false,
            },
        ];
        st.egress = EgressState::Current;
    }
    f.api.data.lock().unwrap().list = vec![
        Registration { id: 7, name: "dyna-ci-pve-working".to_owned(), status: "offline".to_owned(), busy: false },
        Registration { id: 8, name: "dyna-ci-pve-dead".to_owned(), status: "offline".to_owned(), busy: false },
        Registration { id: 9, name: "dyna-ci-pve-busy".to_owned(), status: "offline".to_owned(), busy: true },
        Registration { id: 10, name: "dyna-ci-pve-online".to_owned(), status: "online".to_owned(), busy: false },
        Registration { id: 11, name: "someone-elses-runner".to_owned(), status: "offline".to_owned(), busy: false },
    ];
    f.tick().await;
    assert_eq!(f.driver("pve").state.lock().unwrap().removed, vec!["dyna-ci-pve-dead"]);
    assert_eq!(f.api.data.lock().unwrap().deleted, vec![8]);
    f.scale(2).await;
    assert_eq!(f.sets.data.lock().unwrap().names.len(), 1);
    f.stop().await;
}

#[tokio::test]
async fn reap_runs_hourly() {
    let f = Fixture::new(1);
    f.tick().await;
    f.clock.advance(59 * 60);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().listed, 1);
    f.clock.advance(2 * 60);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().listed, 2);
    f.stop().await;
}

#[tokio::test]
async fn lease_renews_every_five_minutes_while_host_is_pooled() {
    let f = Fixture::new(1);
    f.tick().await;
    assert_eq!(
        f.api.data.lock().unwrap().leases,
        vec![f.clock.now() + LEASE_FOR_SECS]
    );
    f.clock.advance(LEASE_EVERY_SECS - 1);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.clock.advance(1);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn lease_renews_on_first_pass_after_restart() {
    let mut f = Fixture::new(1);
    f.tick().await;
    f.stop().await;
    f.pool = Arc::new(Pool::new(
        Arc::clone(&f.store) as Arc<dyn CiStore>,
        Arc::clone(&f.hosts) as Arc<dyn HostProvider>,
        Arc::clone(&f.api) as Arc<dyn GitHubApi>,
        Arc::clone(&f.sets) as Arc<dyn ScalesetClient>,
        Arc::clone(&f.clock) as Arc<dyn Clock>,
    ));
    f.clock.advance(60);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);
    assert_eq!(
        f.api.data.lock().unwrap().leases[1],
        f.clock.now() + LEASE_FOR_SECS
    );
    f.stop().await;
}

#[tokio::test]
async fn lease_renews_with_every_slot_busy() {
    let f = Fixture::new(1);
    {
        let pve = f.driver("pve");
        let mut st = pve.state.lock().unwrap();
        st.runners.push(Runner {
            name: "dyna-ci-pve-1".to_owned(),
            repo: REPO.to_owned(),
            id: 100,
            slot: 0,
            size: box_size(BoxSizeName::Small),
            running: true,
        });
        st.egress = EgressState::Current;
    }
    assert_eq!(f.scale(1).await, 0);
    f.tick().await;
    f.clock.advance(10 * 60);
    f.scale(1).await;
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn lease_holds_for_host_without_room_but_not_without_host() {
    let f = Fixture::new(1);
    f.store.data.lock().unwrap().hosts[0].disk_bytes = 0;
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.clock.advance(LEASE_EVERY_SECS);
    f.store.data.lock().unwrap().hosts[0].ci = false;
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.store.data.lock().unwrap().hosts[0].ci = true;
    f.driver("pve").state.lock().unwrap().list_err = Some(CiError::Other("unreachable".to_owned()));
    let _ = f.pool.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.driver("pve").state.lock().unwrap().list_err = None;
    f.store.data.lock().unwrap().repos[0].only = vec!["other".to_owned()];
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.store.data.lock().unwrap().repos[0].only.clear();
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn lease_needs_listener_that_has_not_failed() {
    let f = Fixture::new(1);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.stop().await;
    f.sets.data.lock().unwrap().listen_err = Some(CiError::Other("unauthorized".to_owned()));
    f.clock.advance(LEASE_EVERY_SECS);
    let _ = f.pool.tick().await;
    sleep(Duration::from_millis(20)).await;
    f.clock.advance(LEASE_EVERY_SECS);
    let _ = f.pool.tick().await;
    sleep(Duration::from_millis(20)).await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);

    f.sets.data.lock().unwrap().listen_err = None;
    let _ = f.pool.tick().await;
    f.scale(0).await;
    f.clock.advance(LEASE_EVERY_SECS);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn lease_is_written_before_the_sweep() {
    let f = Fixture::new(1);
    f.driver("pve").state.lock().unwrap().runners.push(Runner {
        name: "dyna-ci-pve-1".to_owned(),
        repo: REPO.to_owned(),
        id: 100,
        slot: 0,
        size: box_size(BoxSizeName::Small),
        running: true,
    });
    let leases_at_sweep = Arc::new(AtomicIsize::new(-1));
    let api_c = Arc::clone(&f.api);
    let seen_c = Arc::clone(&leases_at_sweep);
    *f.driver("pve").on_egress.lock().unwrap() = Some(Arc::new(move || {
        seen_c.store(api_c.data.lock().unwrap().leases.len() as isize, Ordering::SeqCst);
    }));
    f.tick().await;
    assert_eq!(leases_at_sweep.load(Ordering::SeqCst), 1);
    f.stop().await;
}

#[tokio::test]
async fn no_hosts_means_no_lease() {
    let f = Fixture::new(1);
    f.store.data.lock().unwrap().hosts.clear();
    f.tick().await;
    assert!(f.api.data.lock().unwrap().leases.is_empty());
    f.stop().await;
}

#[tokio::test]
async fn lease_follows_rules_naming_of_pool() {
    let f = Fixture::new(1);
    f.store.data.lock().unwrap().hosts[0].pool = "burst".to_owned();
    f.store.data.lock().unwrap().repos[0].only = vec!["other".to_owned()];
    f.tick().await;
    assert!(f.api.data.lock().unwrap().leases.is_empty());
    f.store.data.lock().unwrap().repos[0].only = vec!["burst".to_owned()];
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.stop().await;
}
