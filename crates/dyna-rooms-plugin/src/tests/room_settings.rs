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
