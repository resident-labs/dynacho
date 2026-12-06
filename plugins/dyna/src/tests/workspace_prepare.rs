use super::*;

async fn post_and_wake(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    text: &str,
) {
    owner_call(
        state,
        host,
        "owner_post",
        json!({ "room_id": room_id, "text": text }),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: session_id.to_owned(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(state, host, room_id, session_id)
        .await
        .unwrap();
}

#[tokio::test]
async fn workspace_prepare_tracks_compute_generation_and_reruns_when_recreated() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.sandbox_instance_id.lock().unwrap() = Some("box-1".to_owned());
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "cf-container" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    post_and_wake(&state, &host, room_id, root_id, "turn 1").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
    assert_eq!(
        host.workspace_prepares.lock().unwrap()[0]["session_name"],
        "root"
    );

    post_and_wake(&state, &host, room_id, root_id, "turn 2").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);

    *host.sandbox_instance_id.lock().unwrap() = Some("box-2".to_owned());
    post_and_wake(&state, &host, room_id, root_id, "turn 3").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);

    post_and_wake(&state, &host, room_id, root_id, "turn 4").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn workspace_prepare_without_generation_prepares_once_per_provider() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "cf-container" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    post_and_wake(&state, &host, room_id, root_id, "turn 1").await;
    post_and_wake(&state, &host, room_id, root_id, "turn 2").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);

    owner_call(
        &state,
        &host,
        "owner_set_session_compute",
        json!({ "room_id": room_id, "session_id": root_id, "provider_id": "podman-a" }),
    )
    .await
    .unwrap();
    post_and_wake(&state, &host, room_id, root_id, "turn 3").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn workspace_prepare_fails_closed_without_compute_and_fails_turn_on_prepare_error() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.sandbox_not_ready.lock().unwrap() = true;
    let room: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "no-compute", "root_profile": "haiku" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": room.room.id, "text": "needs compute" }),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, &room.room.id, &room.root_session.id)
        .await
        .unwrap();
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(host.workspace_prepares.lock().unwrap().is_empty());

    *host.sandbox_not_ready.lock().unwrap() = false;
    *host.workspace_prepare_error.lock().unwrap() = Some("clone boom".to_owned());
    let boxed: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "boxed", "root_profile": "haiku", "runtime": "cf-container" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": boxed.room.id, "text": "hi boxed" }),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, &boxed.room.id, &boxed.root_session.id)
        .await
        .unwrap();

    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
    let feed = store::read_feed(&host, &boxed.room.id, 0, Some(50))
        .await
        .unwrap();
    assert!(feed.iter().any(|ev| ev.post.text.contains("clone boom")));
}
