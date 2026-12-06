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
async fn workspace_prepare_tracks_box_instance_id_and_reruns_when_recreated() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.sandbox_instance_id.lock().unwrap() = Some("box-1".to_owned());
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    post_and_wake(&state, &host, room_id, root_id, "turn 1").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
    assert_eq!(host.workspace_prepares.lock().unwrap()[0]["session_name"], "root");

    post_and_wake(&state, &host, room_id, root_id, "turn 2").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);

    *host.sandbox_instance_id.lock().unwrap() = Some("box-2".to_owned());
    post_and_wake(&state, &host, room_id, root_id, "turn 3").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);

    post_and_wake(&state, &host, room_id, root_id, "turn 4").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn workspace_prepare_without_instance_id_prepares_once_per_runtime() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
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
        "set_room_runtime",
        json!({ "room_id": room_id, "runtime": "incus-b" }),
    )
    .await
    .unwrap();
    post_and_wake(&state, &host, room_id, root_id, "turn 3").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn workspace_prepare_skips_local_sessions_and_fails_turn_on_prepare_error() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let local_room: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "local-room", "root_profile": "haiku", "runtime": "local" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    post_and_wake(
        &state,
        &host,
        &local_room.room.id,
        &local_room.root_session.id,
        "hi local",
    )
    .await;
    assert!(host.sandbox_ensures.lock().unwrap().is_empty());
    assert!(host.workspace_prepares.lock().unwrap().is_empty());

    *host.workspace_prepare_error.lock().unwrap() = Some("clone boom".to_owned());
    let boxed: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "boxed", "root_profile": "haiku", "runtime": "incus-a" }),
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

    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
    let feed = store::read_feed(&host, &boxed.room.id, 0, Some(50))
        .await
        .unwrap();
    assert!(feed.iter().any(|ev| ev.post.text.contains("clone boom")));
}

#[tokio::test]
async fn workspace_prepare_and_system_prompt_read_room_repos() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "resident-labs/dynacho" }),
    )
    .await
    .unwrap();

    post_and_wake(&state, &host, room_id, root_id, "turn 1").await;
    assert_eq!(
        host.workspace_prepares.lock().unwrap()[0]["repos"],
        json!(["resident-labs/dynacho"])
    );
    let rt = load_session(&state, &host, room_id, root_id).await.unwrap();
    assert!(rt.value.prepared_box.is_none());
    drop(rt);

    post_and_wake(&state, &host, room_id, root_id, "turn 2").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);

    let prompt = crate::workspace::on_system_prompt(
        &host,
        json!({ "session_id": root_id, "sections": [] }),
    )
    .await
    .unwrap();
    let sections = prompt["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["id"], "dyna.rooms.repos");
    assert_eq!(
        sections[0]["content"],
        "Configured room repositories: resident-labs/dynacho"
    );
}

#[tokio::test]
async fn adding_room_repo_invalidates_prepared_box() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({ "name": "demo", "root_profile": "haiku", "runtime": "incus-a" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);

    post_and_wake(&state, &host, room_id, root_id, "turn 1").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);
    post_and_wake(&state, &host, room_id, root_id, "turn 2").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 1);

    owner_call(
        &state,
        &host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "resident-labs/dynacho" }),
    )
    .await
    .unwrap();
    post_and_wake(&state, &host, room_id, root_id, "turn 3").await;
    assert_eq!(host.workspace_prepares.lock().unwrap().len(), 2);
    assert_eq!(
        host.workspace_prepares.lock().unwrap()[1]["repos"],
        json!(["resident-labs/dynacho"])
    );
}
