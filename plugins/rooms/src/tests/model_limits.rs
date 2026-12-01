use super::*;

#[tokio::test]
async fn a_started_turn_carries_the_resolved_vision_support_and_context_window() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "go"}))
        .await
        .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: root_id.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed { answer: "done".to_owned() },
        steps_executed: 1,
    }));

    wake::wake_session(&state, &host, room_id, root_id).await.unwrap();

    let reqs = host.turn_reqs.lock().unwrap();
    assert_eq!(reqs[0].supports_vision, Some(false));
    assert_eq!(reqs[0].context_window, Some(200_000));
}
