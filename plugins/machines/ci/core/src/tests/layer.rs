use std::sync::Arc;
use std::time::Duration;

use crate::pool_build::RETRY_AFTER_SECS;
use crate::tests::harness::{FakeLayers, Fixture, ready_host};
use crate::traits::CiError;
use crate::types::{CiRepo, GIB, RunnerLayer};

#[tokio::test]
async fn runner_starts_on_rooms_image_or_shared_one() {
    for (id, want) in [("abc12345", "layer-abc12345"), ("", "image")] {
        let layers = Arc::new(FakeLayers::default());
        *layers.id.lock().unwrap() = id.to_owned();
        let f = Fixture::new(0).with_layers(layers);
        f.scale(1).await;
        let pve = f.driver("pve");
        let st = pve.state.lock().unwrap();
        assert_eq!(st.specs.len(), 1);
        assert_eq!(st.specs[0].image, want);
    }
}

#[tokio::test]
async fn placement_prefers_host_with_rooms_image() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    let f = Fixture::new(0).with_layers(layers);
    f.store.data.lock().unwrap().hosts[0].mem_bytes = 128 * GIB;
    let desktop = f.add_host(ready_host("desktop", 32 * GIB));
    {
        let mut st = f.pool.mu.lock().await;
        st.images
            .insert(("pve".to_owned(), String::new()), "image".to_owned());
        st.images
            .insert(("desktop".to_owned(), String::new()), "image".to_owned());
        st.images.insert(
            ("desktop".to_owned(), "abc12345".to_owned()),
            "layer-abc12345".to_owned(),
        );
    }
    f.scale(1).await;
    assert_eq!(desktop.state.lock().unwrap().runners.len(), 1);
    assert!(f.driver("pve").state.lock().unwrap().runners.is_empty());
}

#[tokio::test]
async fn failed_layer_build_falls_back_to_shared_and_shows_problem() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    let f = Fixture::new(0).with_layers(Arc::clone(&layers));
    f.driver("pve").state.lock().unwrap().fail_layer =
        Some(CiError::Other("apt: no such package".to_owned()));
    f.scale(1).await;
    assert_eq!(f.driver("pve").state.lock().unwrap().specs[0].image, "image");
    let probs = f.pool.problems();
    let pve_probs = probs.get("pve").unwrap();
    assert_eq!(pve_probs.len(), 1);
    assert_eq!(pve_probs[0].room, "room");
    assert_eq!(pve_probs[0].image, "abc12345");
    assert!(pve_probs[0].reason.contains("no such package"));
    let layer_ref = RunnerLayer {
        room: "room".to_owned(),
        id: "abc12345".to_owned(),
        context: Vec::new(),
    };
    assert_eq!(
        f.pool.mu.lock().await.image_for("pve", Some(&layer_ref)),
        "image"
    );
    f.driver("pve").state.lock().unwrap().fail_layer = None;
    *layers.id.lock().unwrap() = "def67890".to_owned();
    f.scale(2).await;
    assert_eq!(
        f.driver("pve").state.lock().unwrap().specs[1].image,
        "layer-def67890"
    );
    assert!(f.pool.problems().get("pve").is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn host_that_missed_save_builds_current_image() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "aaaa1111".to_owned();
    let f = Fixture::new(0).with_layers(Arc::clone(&layers));
    f.tick().await;
    assert_eq!(
        f.driver("pve").state.lock().unwrap().layer_builds,
        vec!["aaaa1111"]
    );
    *layers.id.lock().unwrap() = "bbbb2222".to_owned();
    let late = f.add_host(ready_host("late", 32 * GIB));
    f.tick().await;
    assert_eq!(late.state.lock().unwrap().layer_builds, vec!["bbbb2222"]);
    assert_eq!(
        f.driver("pve").state.lock().unwrap().layer_builds,
        vec!["aaaa1111", "bbbb2222"]
    );
    f.tick().await;
    assert_eq!(late.state.lock().unwrap().layer_builds.len(), 1);
    assert_eq!(f.driver("pve").state.lock().unwrap().layer_builds.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn failed_builds_problem_carries_build_output() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    let f = Fixture::new(0).with_layers(layers);
    f.driver("pve").state.lock().unwrap().fail_layer = Some(CiError::Build {
        message: "podman build failed".to_owned(),
        log_tail: "Step 2/3\nE: Unable to locate package nonesuch\n".to_owned(),
    });
    f.scale(1).await;
    let probs = f.pool.problems();
    let pve_probs = probs.get("pve").unwrap();
    assert_eq!(pve_probs.len(), 1);
    assert!(pve_probs[0].reason.contains("Unable to locate package nonesuch"));
    assert!(!pve_probs[0].reason.contains('\n'));
}

#[tokio::test]
async fn hanging_layer_build_times_out_alone() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    layers
        .others
        .lock()
        .unwrap()
        .insert("other".to_owned(), "def67890".to_owned());
    let mut f = Fixture::new(0).with_layers(layers);
    let pool = (*f.pool).clone_with_limits(Some(Duration::from_millis(20)), None);
    f.pool = Arc::new(pool);
    f.store.data.lock().unwrap().repos.push(CiRepo {
        repo: "owner/other".to_owned(),
        room: "other".to_owned(),
        max: 0,
        only: Vec::new(),
    });
    f.driver("pve").state.lock().unwrap().hang_layer = true;
    f.tick().await;
    let probs = f.pool.problems();
    let pve_probs = probs.get("pve").unwrap();
    assert_eq!(pve_probs.len(), 2);
    assert!(pve_probs.iter().all(|p| p.reason.contains("took longer than")));
    assert_eq!(f.driver("pve").state.lock().unwrap().layer_builds.len(), 2);
    f.stop().await;
}

#[tokio::test]
async fn failed_build_is_retried_every_five_minutes() {
    for mode in ["layer", "shared"] {
        let layers = Arc::new(FakeLayers::default());
        *layers.id.lock().unwrap() = "abc12345".to_owned();
        let f = Fixture::new(0).with_layers(layers);
        let d = f.driver("pve");
        if mode == "layer" {
            d.state.lock().unwrap().fail_layer = Some(CiError::Other("boom".to_owned()));
        } else {
            d.state.lock().unwrap().fail_shared = Some(CiError::Other("no network".to_owned()));
        }
        f.tick().await;
        let first = d.state.lock().unwrap().builds;
        f.clock.advance(RETRY_AFTER_SECS - 1);
        f.tick().await;
        assert_eq!(d.state.lock().unwrap().builds, first, "{mode}");
        f.clock.advance(2);
        f.tick().await;
        assert!(d.state.lock().unwrap().builds > first, "{mode}");
        f.stop().await;
    }
}

#[tokio::test]
async fn unreadable_room_image_stops_no_other_room() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    layers
        .broken
        .lock()
        .unwrap()
        .insert("other".to_owned(), "disk I/O error".to_owned());
    let f = Fixture::new(0).with_layers(layers);
    f.store.data.lock().unwrap().repos.push(CiRepo {
        repo: "owner/other".to_owned(),
        room: "other".to_owned(),
        max: 0,
        only: Vec::new(),
    });
    f.tick().await;
    assert!(!f.api.data.lock().unwrap().leases.is_empty());
    assert_eq!(
        f.driver("pve").state.lock().unwrap().layer_builds,
        vec!["abc12345"]
    );
    let probs = f.pool.problems();
    let pve_probs = probs.get("pve").unwrap();
    assert_eq!(pve_probs.len(), 1);
    assert_eq!(pve_probs[0].room, "other");
    assert!(pve_probs[0].reason.contains("disk I/O error"));
    f.stop().await;
}

#[tokio::test]
async fn room_that_drops_image_leaves_no_problem_or_image() {
    let layers = Arc::new(FakeLayers::default());
    *layers.id.lock().unwrap() = "abc12345".to_owned();
    let f = Fixture::new(0).with_layers(Arc::clone(&layers));
    f.driver("pve").state.lock().unwrap().fail_layer = Some(CiError::Other("boom".to_owned()));
    f.tick().await;
    assert_eq!(f.pool.problems().get("pve").unwrap().len(), 1);
    *layers.id.lock().unwrap() = String::new();
    f.tick().await;
    assert!(f.pool.problems().get("pve").is_none_or(Vec::is_empty));
    assert!(
        f.driver("pve")
            .state
            .lock()
            .unwrap()
            .pruned
            .last()
            .unwrap()
            .is_empty()
    );
    assert!(f.pool.mu.lock().await.fell_back.is_empty());
    f.stop().await;
}
