use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::Notify;

use crate::pool_build::runner_box;
use crate::tests::harness::{Fixture, ready_host};
use crate::traits::CiError;
use crate::types::{
    BoxSizeName, GIB, HostState, PendingReason, PoolNode, RUNNER_SLOTS, ServiceHold, box_size,
};

#[tokio::test]
async fn placement_picks_ci_on_host_by_free_memory() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].mem_bytes = 32 * GIB;
    let big = f.add_host(ready_host("big", 128 * GIB));
    let mut off = ready_host("biggest", 512 * GIB);
    off.ci = false;
    let biggest = f.add_host(off);
    f.scale(1).await;
    assert_eq!(big.state.lock().unwrap().runners.len(), 1);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    assert!(biggest.state.lock().unwrap().runners.is_empty());
    f.scale(2).await;
    assert_eq!(big.state.lock().unwrap().runners.len(), 2);
}

#[tokio::test]
async fn ci_off_host_is_skipped_even_when_only_one_that_fits() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].ci = false;
    let mut small = ready_host("small", 4 * GIB);
    small.cpus = 1;
    f.add_host(small);
    assert_eq!(f.scale(1).await, 0);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
}

#[tokio::test]
async fn job_no_host_takes_waits_for_node_of_rooms_pool() {
    let f = Fixture::new(0);
    {
        let mut d = f.store.data.lock().unwrap();
        d.repos[0].only = vec!["boats".to_owned()];
        d.pools.push(PoolNode {
            name: "boats".to_owned(),
            max: 2,
            per_session: false,
        });
    }
    assert_eq!(f.scale(1).await, 2);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    let (placed, waiting) = f.pool.runners();
    assert!(placed.is_empty());
    assert_eq!(waiting.len(), 1);
    assert_eq!(f.telemetry.kicks.load(Ordering::SeqCst), 1);
    assert_eq!(waiting[0].record.room, "room");
    assert_eq!(waiting[0].record.size.name, BoxSizeName::Large);
    assert_eq!(waiting[0].only, vec!["boats"]);
    assert!(waiting[0].want_run);
    assert_eq!(waiting[0].record.reason, PendingReason::PoolNode);

    f.scale(1).await;
    assert_eq!(f.telemetry.kicks.load(Ordering::SeqCst), 1);

    let mut node = ready_host("boats-1", 32 * GIB);
    node.pool = "boats".to_owned();
    node.rooms = vec!["room".to_owned()];
    let d = f.add_host(node);
    assert!(f.scale(1).await >= 1);
    assert_eq!(d.state.lock().unwrap().runners.len(), 1);
    let (placed, waiting) = f.pool.runners();
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].host, "boats-1");
    assert!(waiting.is_empty());
    assert_eq!(f.telemetry.kicks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn per_session_node_takes_job_it_was_made_for() {
    let f = Fixture::new(0);
    {
        let mut d = f.store.data.lock().unwrap();
        d.repos[0].only = vec!["ships".to_owned()];
        d.pools.push(PoolNode {
            name: "ships".to_owned(),
            max: 4,
            per_session: true,
        });
    }
    f.scale(2).await;
    let (_, waiting) = f.pool.runners();
    assert_eq!(waiting.len(), 2);
    assert_ne!(waiting[0].record.id, waiting[1].record.id);

    let mut node = ready_host("ships-1", 32 * GIB);
    node.pool = "ships".to_owned();
    node.assigned_box = waiting[1].record.id.clone();
    let d = f.add_host(node);
    f.scale(2).await;
    let (_, still) = f.pool.runners();
    assert_eq!(d.state.lock().unwrap().runners.len(), 1);
    assert_eq!(still.len(), 1);
    assert_eq!(still[0].record.id, waiting[0].record.id);
}

#[tokio::test]
async fn node_with_runner_not_drained_and_drained_host_takes_none() {
    let f = Fixture::new(0);
    f.scale(1).await;
    let mut drained = false;
    let err = f
        .pool
        .hold("pve", || {
            drained = true;
            Ok(())
        })
        .await;
    assert!(matches!(err, Err(CiError::HostHeld(_))));
    assert!(!drained);

    f.driver("pve").state.lock().unwrap().runners.clear();
    f.scale(0).await;
    f.pool
        .hold("pve", || {
            f.store.data.lock().unwrap().hosts[0].state = HostState::Draining;
            Ok(())
        })
        .await
        .unwrap();
    let late = runner_box("late", "pve", box_size(BoxSizeName::Large));
    assert!(f.pool.claim(late, None).await.is_err());
}

#[tokio::test]
async fn placement_prefers_host_with_runner_image() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts[0].mem_bytes = 128 * GIB;
    let ready = f.add_host(ready_host("desktop", 32 * GIB));
    f.pool
        .mu
        .lock()
        .await
        .images
        .insert(("desktop".to_owned(), String::new()), "image".to_owned());
    f.scale(1).await;
    assert_eq!(ready.state.lock().unwrap().runners.len(), 1);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    assert_eq!(f.driver("pve").state.lock().unwrap().builds, 0);

    for _ in 0..RUNNER_SLOTS {
        f.scale(RUNNER_SLOTS + 1).await;
    }
    assert!(!f.driver("pve").state.lock().unwrap().runners.is_empty());
    assert_eq!(f.driver("pve").state.lock().unwrap().builds, 1);
}

#[tokio::test]
async fn build_ahead_does_not_hold_pool_lock() {
    let f = Fixture::new(0);
    let release = Arc::new(Notify::new());
    *f.driver("pve").gate.lock().unwrap() = Some(Arc::clone(&release));
    f.pool.tick().await.unwrap();
    f.scale(1).await;
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
    release.notify_waiters();
    f.stop().await;
    assert_eq!(
        f.pool
            .mu
            .lock()
            .await
            .images
            .get(&("pve".to_owned(), String::new()))
            .map(String::as_str),
        Some("image")
    );
    assert_eq!(f.driver("pve").state.lock().unwrap().builds, 1);
}

#[tokio::test]
async fn runner_claim_rechecks_service_reservations_after_survey() {
    let f = Fixture::new(0);
    let size = box_size(BoxSizeName::Large);
    {
        let mut shown = f.pool.shown.lock().unwrap();
        for i in 0..3 {
            shown
                .placed
                .push(runner_box(&format!("existing-{i}"), "pve", size));
        }
    }
    f.store.data.lock().unwrap().hosts[0]
        .services
        .push(ServiceHold {
            id: "svc_1".to_owned(),
            cpu_milli: 1000,
            mem_bytes: 16 * GIB,
            disk_bytes: 0,
        });
    assert!(
        f.pool
            .claim(runner_box("new", "pve", size), None)
            .await
            .is_err()
    );
    assert_eq!(f.pool.shown.lock().unwrap().placed.len(), 3);
}
