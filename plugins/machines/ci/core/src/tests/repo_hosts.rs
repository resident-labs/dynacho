use crate::pool::LEASE_EVERY_SECS;
use crate::tests::harness::{Fixture, ready_host};
use crate::types::GIB;

#[tokio::test]
async fn repository_hosts_override_room_for_placement_and_lease() {
    let f = Fixture::new(1);
    let room_only = vec!["agents".to_owned()];
    let set_repo_only = |override_hosts: Vec<String>| {
        let effective = if override_hosts.is_empty() {
            room_only.clone()
        } else {
            override_hosts
        };
        f.store.data.lock().unwrap().repos[0].only = effective;
    };

    set_repo_only(vec!["pve".to_owned()]);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);
    f.scale(1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 1);

    set_repo_only(vec!["other".to_owned()]);
    f.clock.advance(LEASE_EVERY_SECS);
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);

    set_repo_only(Vec::new());
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 1);

    let agents = f.add_host(ready_host("agents", 64 * GIB));
    f.tick().await;
    assert_eq!(f.api.data.lock().unwrap().leases.len(), 2);

    f.driver("pve").state.lock().unwrap().runners.clear();
    f.scale(1).await;
    assert_eq!(agents.state.lock().unwrap().runners.len(), 1);
    f.stop().await;
}
