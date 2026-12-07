use crate::manifest::TOPIC_PROFILES_LOOKUP;

use super::*;

async fn close_during_lookup(
    state: &RoomsState,
    host: &FakeHost,
    (room_id, worker_id): (&str, &str),
    barrier: &Barrier,
) {
    barrier.entered.notified().await;
    let active = load_session(state, host, room_id, worker_id)
        .await
        .unwrap()
        .value
        .active_turn;
    assert!(active.is_none(), "the lookup must precede the claim");
    let closed = owner_call(
        state,
        host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": worker_id }),
    )
    .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    assert!(
        quota_deferral::stored_wait(host, room_id, worker_id)
            .await
            .is_none()
    );
    barrier.release.notify_one();
}

#[tokio::test]
async fn a_close_during_profile_lookup_stops_the_wake_before_it_dispatches() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = quota_deferral::managed_host();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let worker_id = worker.session.id.clone();
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();
    quota_deferral::wait(&host, None);
    wake::wake_session(&state, &host, &room_id, &worker_id)
        .await
        .unwrap();
    assert!(
        quota_deferral::stored_wait(&host, &room_id, &worker_id)
            .await
            .is_some()
    );
    let barrier = host.barrier(&format!("topic:{TOPIC_PROFILES_LOOKUP}"));

    let wake = wake::wake_session(&state, &host, &room_id, &worker_id);
    let (wake_res, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(
            wake,
            close_during_lookup(&state, &host, (&room_id, &worker_id), &barrier)
        )
    })
    .await
    .expect("close must finish during lookup");

    wake_res.unwrap();
    assert!(
        host.turn_reqs.lock().unwrap().is_empty(),
        "the wake dispatched run_turn after the session closed during lookup"
    );
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert!(
        quota_deferral::stored_wait(&host, &room_id, &worker_id)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn a_closed_room_session_is_recognised_without_listing_sessions() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let worker_id = worker.session.id.clone();
    let closed = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &worker_id }),
    )
    .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    *host
        .list_session_calls
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = 0;

    assert!(
        crate::closed_turn::is_closed_room_session(&host, &worker_id).await,
        "a closed room session was not recognised"
    );
    crate::closed_turn::cancel_starting_turn(
        &host,
        &json!({ "session_id": &worker_id, "phase": { "phase": "pending_model" } }),
    )
    .await;
    assert_eq!(
        *host
            .list_session_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        0,
        "the closed-turn check listed sessions from the host"
    );
    let cancels = host
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert!(
        cancels
            .iter()
            .any(|(_, input)| input["session_id"] == worker_id.as_str()),
        "the starting turn of a closed session was not cancelled: {cancels:?}"
    );
}
