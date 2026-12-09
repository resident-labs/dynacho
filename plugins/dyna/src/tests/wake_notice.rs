use crate::turn_handoff::{START_MARKER, StartMarker, take_start_marker};

use super::*;

async fn started_worker(state: &RoomsState, host: &FakeHost, room_id: &str, root: &str) -> String {
    let worker: StartSessionRes = decode(
        link_call(
            state,
            host,
            "start_session",
            json!({"room_id": room_id, "name": "worker", "parent": root, "profile": "test", "brief": "private brief", "step_budget": 1}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    worker.session.id
}

fn event(sid: &str, phase: &str) -> Value {
    json!({"session_id": sid, "turn_id": 1, "step": 0, "phase": {"phase": phase}})
}

async fn woke_notices(host: &FakeHost, room_id: &str) -> Vec<FeedEntry> {
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.from == Principal::Engine && e.post.text.ends_with(" woke."))
        .collect()
}

async fn set_parked(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str, parked: bool) {
    let mut rt = load_session(state, host, room_id, sid).await.unwrap();
    rt.value.active_turn.as_mut().unwrap().parked = parked;
    rt.save(host).await.unwrap();
}

#[tokio::test]
async fn only_the_first_pending_event_inside_the_marked_run_posts_a_muted_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sid = started_worker(&state, &host, room_id, &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &sid, "turn_a").await;

    START_MARKER
        .scope(StartMarker::new(&sid, "turn_a"), async {
            wake::on_turn_started(&state, &host, &event(&sid, "failed")).await;
            wake::on_turn_started(&state, &host, &json!({"session_id": &sid})).await;
            assert!(woke_notices(&host, room_id).await.is_empty());
            wake::on_turn_started(&state, &host, &event(&sid, "pending_model")).await;
            wake::on_turn_started(&state, &host, &event(&sid, "pending_exec")).await;
            wake::on_turn_started(&state, &host, &event(&sid, "pending_model")).await;
        })
        .await;
    let found = woke_notices(&host, room_id).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].post.text, "worker woke.");
    assert!(found[0].post.mentions.is_empty());
    assert!(found[0].deliveries.iter().all(|d| !d.wake));
}

#[tokio::test]
async fn events_outside_a_matching_marked_run_post_no_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sid = started_worker(&state, &host, room_id, &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &sid, "turn_a").await;
    let pending = event(&sid, "pending_model");

    wake::on_turn_started(&state, &host, &pending).await;

    START_MARKER
        .scope(StartMarker::new("ses_other", "turn_a"), async {
            wake::on_turn_started(&state, &host, &pending).await;
        })
        .await;
    START_MARKER
        .scope(StartMarker::new(&sid, "turn_old"), async {
            wake::on_turn_started(&state, &host, &pending).await;
        })
        .await;
    set_parked(&state, &host, room_id, &sid, true).await;
    START_MARKER
        .scope(StartMarker::new(&sid, "turn_a"), async {
            wake::on_turn_started(&state, &host, &pending).await;
        })
        .await;
    assert!(woke_notices(&host, room_id).await.is_empty());
}

#[tokio::test]
async fn a_spawned_or_concurrent_call_does_not_inherit_the_marker() {
    let marked = StartMarker::new("ses_a", "turn_a");
    let (inside, spawned, outside) = START_MARKER
        .scope(marked, async {
            let spawned = tokio::spawn(async { take_start_marker("ses_a") }).await.unwrap();
            let inside = take_start_marker("ses_a");
            (inside, spawned, take_start_marker("ses_a"))
        })
        .await;
    assert_eq!(inside.as_deref(), Some("turn_a"));
    assert_eq!(spawned, None);
    assert_eq!(outside, None);
    assert_eq!(take_start_marker("ses_a"), None);

    let direct = tokio::spawn(async { take_start_marker("ses_a") });
    let scoped = START_MARKER
        .scope(StartMarker::new("ses_a", "turn_b"), async {
            tokio::task::yield_now().await;
            take_start_marker("ses_a")
        })
        .await;
    assert_eq!(direct.await.unwrap(), None);
    assert_eq!(scoped.as_deref(), Some("turn_b"));
}
