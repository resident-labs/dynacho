use crate::tests::harness::{Fixture, REPO, ready_host};
use crate::types::{BoxSizeName, EgressState, GIB, HostHealth, Runner, box_size};

#[tokio::test]
async fn degraded_still_counts_running_runners() {
    let f = Fixture::new(1);
    assert_eq!(f.scale(1).await, 1);
    f.add_host(ready_host("second", 64 * GIB));
    f.telemetry
        .health
        .lock()
        .unwrap()
        .insert("pve".to_owned(), HostHealth::Degraded);
    f.scale(1).await;
    let count = f.driver("pve").state.lock().unwrap().runners.len()
        + f.driver("second").state.lock().unwrap().runners.len();
    assert_eq!(count, 1);
    f.stop().await;
}

#[tokio::test]
async fn degraded_scheduling_health_stops_new_runners() {
    let f = Fixture::new(2);
    f.telemetry
        .health
        .lock()
        .unwrap()
        .insert("pve".to_owned(), HostHealth::Degraded);
    assert_eq!(f.scale(1).await, 0);
    assert!(f.sets.data.lock().unwrap().names.is_empty());
    assert_eq!(f.driver("pve").state.lock().unwrap().list_calls, 0);
    f.telemetry
        .health
        .lock()
        .unwrap()
        .insert("pve".to_owned(), HostHealth::Healthy);
    assert!(f.scale(1).await > 0);
    f.stop().await;
}

#[tokio::test]
async fn degraded_host_skipped_in_scale_but_swept_in_tick() {
    let f = Fixture::new(2);
    let desktop = f.add_host(ready_host("desktop", 64 * GIB));
    {
        let mut st = desktop.state.lock().unwrap();
        st.runners.push(Runner {
            name: "dyna-ci-desktop-dead".to_owned(),
            repo: REPO.to_owned(),
            id: 9,
            slot: 0,
            size: box_size(BoxSizeName::Large),
            running: false,
        });
        st.egress = EgressState::Stale;
    }
    f.telemetry
        .health
        .lock()
        .unwrap()
        .insert("desktop".to_owned(), HostHealth::Degraded);
    assert!(f.scale(1).await >= 1);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);
    assert_eq!(desktop.state.lock().unwrap().list_calls, 0);
    f.tick().await;
    {
        let st = desktop.state.lock().unwrap();
        assert_eq!(st.list_calls, 1);
        assert!(st.runners.is_empty());
        assert_eq!(st.egress, EgressState::Absent);
    }
    f.stop().await;
}
