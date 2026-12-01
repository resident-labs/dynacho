use super::*;

#[tokio::test]
async fn a_settled_turn_redraws_the_page_last() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "go"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: root_id.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
        steps_executed: 1,
    }));

    wake::wake_session(&state, &host, room_id, root_id)
        .await
        .unwrap();

    let events = host.events.lock().unwrap().clone();
    let kinds: Vec<&str> = events
        .iter()
        .filter(|(topic, _)| topic == nacho_contracts::topics::UI_UPDATED)
        .filter_map(|(_, data)| data["kind"].as_str())
        .collect();
    assert_eq!(kinds.last(), Some(&"turn_settled"));
}
