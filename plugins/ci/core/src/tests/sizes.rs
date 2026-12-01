use std::time::Duration;

use tokio::time::sleep;

use crate::tests::harness::{Fixture, REPO};
use crate::types::{BoxSizeName, SIZES, box_size, set_name};

#[tokio::test]
async fn sizes_map_to_scale_sets() {
    let names: Vec<String> = SIZES
        .iter()
        .map(|&s| {
            let _ = box_size(s);
            set_name(s)
        })
        .collect();
    assert_eq!(
        names,
        vec!["dyna-small", "dyna-medium", "dyna-large", "dyna-xlarge"]
    );
    let f = Fixture::new(0);
    f.tick().await;
    sleep(Duration::from_millis(20)).await;
    let listening = f.sets.data.lock().unwrap().listening.clone();
    for name in names {
        assert_eq!(listening.get(&format!("{REPO} {name}")), Some(&1));
    }
    f.stop().await;
}

#[tokio::test]
async fn each_listener_starts_runners_of_its_size() {
    let f = Fixture::new(0);
    f.scale_size(BoxSizeName::Medium, 1).await;
    f.scale_size(BoxSizeName::XLarge, 1).await;
    {
        let pve = f.driver("pve");
        let st = pve.state.lock().unwrap();
        assert_eq!(st.specs.len(), 2);
        assert_eq!(st.specs[0].size.name, BoxSizeName::Medium);
        assert_eq!(st.specs[1].size.name, BoxSizeName::XLarge);
        assert_eq!(st.specs[1].size.cpus, 16);
    }
    assert_eq!(
        f.sets.data.lock().unwrap().sets,
        vec!["dyna-medium", "dyna-xlarge"]
    );
    f.scale_size(BoxSizeName::Medium, 1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().specs.len(), 2);
}

#[tokio::test]
async fn max_bounds_runners_across_sizes() {
    let f = Fixture::new(2);
    f.scale_size(BoxSizeName::Small, 2).await;
    assert_eq!(f.scale_size(BoxSizeName::Large, 1).await, 0);
    assert_eq!(f.driver("pve").state.lock().unwrap().runners.len(), 2);
}
