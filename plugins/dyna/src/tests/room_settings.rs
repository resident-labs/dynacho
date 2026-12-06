use super::*;

async fn update(state: &RoomsState, host: &FakeHost, input: Value) -> Result<Value, HostError> {
    owner_call(state, host, "update_room", input).await
}

async fn room(state: &RoomsState, host: &FakeHost, room_id: &str) -> Value {
    owner_call(state, host, "get_room", json!({ "room_id": room_id }))
        .await
        .unwrap()
}

#[tokio::test]
async fn update_room_renames_and_keeps_the_rest() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    let updated = update(
        &state,
        &host,
        json!({ "room_id": room_id, "name": "  office " }),
    )
    .await
    .unwrap();
    assert_eq!(updated["name"], "office");
    let stored = room(&state, &host, room_id).await;
    assert_eq!(stored["name"], "office");
    assert_eq!(stored["approval_required"], false);
    assert_eq!(stored["root_session_id"], created.root_session.id.as_str());
    let events = host
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let (topic, data) = events.last().unwrap();
    assert_eq!(topic, nacho_contracts::topics::UI_UPDATED);
    assert_eq!(data["kind"], "room_updated");
}

#[tokio::test]
async fn update_room_sets_approval_and_keeps_the_name() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    update(
        &state,
        &host,
        json!({ "room_id": room_id, "approval_required": true }),
    )
    .await
    .unwrap();
    let stored = room(&state, &host, room_id).await;
    assert_eq!(stored["approval_required"], true);
    assert_eq!(stored["name"], "dyna");
}

#[tokio::test]
async fn update_room_refuses_a_blank_name() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    let err = update(&state, &host, json!({ "room_id": room_id, "name": "   " }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_name");
    assert_eq!(room(&state, &host, room_id).await["name"], "dyna");
}

#[tokio::test]
async fn update_room_on_an_unknown_room_fails() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    setup_room(&state, &host).await;
    let res = update(
        &state,
        &host,
        json!({ "room_id": "room_ghost", "name": "x" }),
    )
    .await;
    assert!(res.is_err());
}

#[tokio::test]
async fn pausing_and_resuming_announce_the_room_on_its_own_topic() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    for paused in [true, false] {
        let req = json!({ "room_id": room_id, "paused": paused });
        owner_call(&state, &host, "owner_set_paused", req)
            .await
            .unwrap();
        let events = host
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (topic, data) = events.last().unwrap();
        assert_eq!(topic, "dyna.room.paused");
        assert_eq!(*data, json!({ "room_id": room_id, "paused": paused }));
    }
}

#[tokio::test]
async fn room_unpause_spawns_wake_for_parked_and_pending_sessions_immediately() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    let root_id = created.root_session.id.as_str();
    let worker = start_child(&state, &host, room_id, "worker", root_id).await;
    let closed = start_child(&state, &host, room_id, "closed", root_id).await;
    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": &closed.session.id }),
    )
    .await
    .unwrap();
    let handler: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({
                "room_id": room_id,
                "name": "handled",
                "parent": root_id,
                "profile": "test",
                "handler_service": "svc.handler",
                "handler_owner": "owner"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": true }))
        .await
        .unwrap();
    host.wakes.lock().unwrap().clear();

    owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": false }))
        .await
        .unwrap();
    let wakes: Vec<String> = host
        .wakes
        .lock()
        .unwrap()
        .iter()
        .map(|(_, sid)| sid.clone())
        .collect();
    assert!(wakes.iter().any(|s| s == root_id));
    assert!(wakes.iter().any(|s| s == &worker.session.id));
    assert!(!wakes.iter().any(|s| s == &closed.session.id));
    assert!(!wakes.iter().any(|s| s == &handler.session.id));
}

#[tokio::test]
async fn paused_room_or_session_does_not_claim_steers_at_pre_model() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id;

    set_active_turn(&state, &host, room_id, &sid, "turn_1").await;
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": room_id, "text": "hold on", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();

    owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": true }))
        .await
        .unwrap();
    let step1 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert!(!step1.messages.iter().any(|m| m.visible));
    let rt = load_session(&state, &host, room_id, &sid).await.unwrap().value;
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);

    owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": false }))
        .await
        .unwrap();
    let mut sess = load_session(&state, &host, room_id, &sid).await.unwrap();
    sess.value.paused = true;
    sess.save(&host).await.unwrap();
    drop(sess);

    let step2 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new()))
        .await
        .unwrap();
    assert!(!step2.messages.iter().any(|m| m.visible));
    let rt = load_session(&state, &host, room_id, &sid).await.unwrap().value;
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);

    let mut sess = load_session(&state, &host, room_id, &sid).await.unwrap();
    sess.value.paused = false;
    sess.save(&host).await.unwrap();
    drop(sess);

    let step3 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 3, Vec::new()))
        .await
        .unwrap();
    assert!(step3.messages.iter().any(|m| m.visible && m.content.contains("hold on")));
}

#[tokio::test]
async fn room_repos_roundtrip_and_validate_owner_name() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();

    let bad = owner_call(
        &state,
        &host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "not-a-repo" }),
    )
    .await
    .unwrap_err();
    assert_eq!(bad.code, "invalid");

    owner_call(
        &state,
        &host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "resident-labs/dynacho" }),
    )
    .await
    .unwrap();
    let listed = owner_call(&state, &host, "list_repos", json!({ "room_id": room_id }))
        .await
        .unwrap();
    assert_eq!(
        listed["repos"],
        json!([{
            "repo": "resident-labs/dynacho",
            "room_id": room_id,
            "pr_events": false,
        }])
    );

    owner_call(
        &state,
        &host,
        "set_repo_pr_events",
        json!({
            "room_id": room_id,
            "repo": "resident-labs/dynacho",
            "pr_events": true,
        }),
    )
    .await
    .unwrap();
    let listed = owner_call(&state, &host, "list_repos", json!({ "room_id": room_id }))
        .await
        .unwrap();
    assert_eq!(listed["repos"][0]["pr_events"], true);

    owner_call(
        &state,
        &host,
        "unregister_repo",
        json!({ "room_id": room_id, "repo": "resident-labs/dynacho" }),
    )
    .await
    .unwrap();
    let listed = owner_call(&state, &host, "list_repos", json!({ "room_id": room_id }))
        .await
        .unwrap();
    assert_eq!(listed["repos"], json!([]));

    let missing = owner_call(
        &state,
        &host,
        "set_repo_pr_events",
        json!({
            "room_id": room_id,
            "repo": "resident-labs/dynacho",
            "pr_events": false,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code, "not_found");
}

#[tokio::test]
async fn migrate_legacy_repos_copies_existing_rooms_and_is_idempotent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.as_str();

    owner_call(
        &state,
        &host,
        "register_repo",
        json!({ "room_id": room_id, "repo": "Resident-Labs/Nacho", "pr_events": false }),
    )
    .await
    .unwrap();

    host.kv.lock().unwrap().insert(
        ("dyna.github".to_owned(), "repos".to_owned()),
        json!({
            "resident-labs/dynacho": {
                "repo": "resident-labs/dynacho",
                "room_id": room_id,
                "registration": "reg_1",
                "pr_events": true
            },
            "resident-labs/nacho": {
                "repo": "resident-labs/nacho",
                "room_id": room_id,
                "registration": "reg_2",
                "pr_events": true
            },
            "resident-labs/orphan": {
                "repo": "resident-labs/orphan",
                "room_id": "room_missing",
                "registration": "reg_3",
                "pr_events": true
            }
        }),
    );

    let first = room_settings::migrate_legacy_repos(&state, &host)
        .await
        .unwrap();
    assert_eq!(first, 1);

    let listed = owner_call(&state, &host, "list_repos", json!({ "room_id": room_id }))
        .await
        .unwrap();
    assert_eq!(
        listed["repos"],
        json!([
            { "repo": "Resident-Labs/Nacho", "room_id": room_id, "pr_events": true },
            { "repo": "resident-labs/dynacho", "room_id": room_id, "pr_events": true }
        ])
    );

    let second = room_settings::migrate_legacy_repos(&state, &host)
        .await
        .unwrap();
    assert_eq!(second, 0);
}

#[tokio::test]
async fn migrate_legacy_repos_is_noop_when_absent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let _ = setup_room(&state, &host).await;

    assert_eq!(
        room_settings::migrate_legacy_repos(&state, &host)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        room_settings::migrate_legacy_repos(&state, &host)
            .await
            .unwrap(),
        0
    );
}
