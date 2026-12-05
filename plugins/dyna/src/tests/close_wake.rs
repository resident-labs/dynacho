use crate::manifest::{TOPIC_PROFILES_LOOKUP, TOPIC_WORKSPACE_PREPARE};

use super::*;

async fn room_with_a_waiting_worker(state: &RoomsState, host: &FakeHost) -> (String, String) {
    *host.sandbox_instance_id.lock().unwrap() = Some("box-1".to_owned());
    let created: CreateRoomRes = decode(
        owner_call(
            state,
            host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let room_id = created.room.id.clone();
    let worker = start_child(state, host, &room_id, "worker", &created.root_session.id).await;
    let worker_id = worker.session.id.clone();
    let _ = owner_call(
        state,
        host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: worker_id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "ok".to_owned(),
            },
            steps_executed: 1,
        }));
    (room_id, worker_id)
}

async fn close_during_preparation(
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
    assert!(
        active.is_some(),
        "the wake should claim its turn before preparing the workspace"
    );
    let closed = owner_call(
        state,
        host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": worker_id }),
    )
    .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    barrier.release.notify_one();
}

#[tokio::test]
async fn a_close_during_profile_lookup_stops_the_wake_before_it_dispatches() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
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
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: worker_id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "ok".to_owned(),
            },
            steps_executed: 1,
        }));
    let barrier = host.barrier_after(&format!("topic:{TOPIC_PROFILES_LOOKUP}"), 2);

    let wake = wake::wake_session(&state, &host, &room_id, &worker_id);
    let (wake_res, ()) = tokio::join!(
        wake,
        close_during_preparation(&state, &host, (&room_id, &worker_id), &barrier)
    );

    wake_res.unwrap();
    assert!(
        host.turn_reqs.lock().unwrap().is_empty(),
        "the wake dispatched run_turn after the session closed during preparation"
    );
    assert!(host.resume_reqs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_close_during_workspace_preparation_stops_the_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, worker_id) = room_with_a_waiting_worker(&state, &host).await;
    let barrier = host.barrier(&format!("topic:{TOPIC_WORKSPACE_PREPARE}"));

    let wake = wake::wake_session(&state, &host, &room_id, &worker_id);
    let (wake_res, ()) = tokio::join!(
        wake,
        close_during_preparation(&state, &host, (&room_id, &worker_id), &barrier)
    );

    wake_res.unwrap();
    assert!(
        host.turn_reqs.lock().unwrap().is_empty(),
        "the wake dispatched run_turn after the session closed"
    );
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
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
