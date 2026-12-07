use super::*;

fn activities(host: &FakeHost) -> Vec<Value> {
    host.session_events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "activity")
        .cloned()
        .collect()
}

#[tokio::test]
async fn fresh_wake_logs_the_claimed_batch_once_without_post_text() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    for text in ["private one", "private two", "private three"] {
        owner_call(
            &state,
            &host,
            "owner_dm",
            json!({"room_id":room,"session_id":sid,"text":text}),
        )
        .await
        .unwrap();
    }
    assert!(activities(&host).is_empty());
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
        steps_executed: 1,
    }));
    for _ in 0..2 {
        wake::wake_session(&state, &host, room, sid).await.unwrap();
    }
    assert_eq!(
        activities(&host),
        [
            json!({"session_id":sid,"kind":"activity","payload":{"text":"Woke for a DM from the owner (+2 other inputs)"}})
        ]
    );
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].prompt.contains("private three"));
    assert!(!turns[0].prompt.contains("Woke for"));
}

#[tokio::test]
async fn steered_post_logs_once_even_when_the_step_is_replayed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    set_active_turn(&state, &host, room, sid, "running").await;
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id":room,"text":"private input"}),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let payload = pre_model_payload(sid.clone(), 1, 2, Vec::new());
        let out = pre_model::on_pre_model_local(&state, &host, payload)
            .await
            .unwrap();
        assert!(
            out.messages
                .iter()
                .any(|m| m.content.contains("private input"))
        );
        assert!(
            !out.messages
                .iter()
                .any(|m| m.content.contains("Added to the running turn"))
        );
    }
    assert_eq!(
        activities(&host),
        [
            json!({"session_id":sid,"kind":"activity","payload":{"text":"Added to the running turn: post from the owner"}})
        ]
    );
}

#[tokio::test]
async fn activity_append_failure_does_not_interrupt_the_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost {
        fail_activity: true,
        ..FakeHost::default()
    };
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id":room,"session_id":sid,"text":"wake me"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
    let rt = load_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(rt.value.open_deliveries[0].state, DeliveryState::Read);
    assert!(rt.value.active_turn.is_none());
    assert!(activities(&host).is_empty());
}

#[tokio::test]
async fn parked_resume_bypasses_start_availability_and_does_not_log_a_wake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = quota_deferral::managed_host();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    set_active_turn(&state, &host, room, sid, "parked").await;
    let mut rt = load_session(&state, &host, room, sid).await.unwrap();
    rt.value.active_turn.as_mut().unwrap().parked = true;
    rt.save(&host).await.unwrap();
    drop(rt);
    quota_deferral::wait(&host, None);
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 2,
        phase: LoopPhase::Completed {
            answer: "done".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(host.resume_reqs.lock().unwrap().len(), 1);
    assert!(host.availability_requests.lock().unwrap().is_empty());
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(activities(&host).is_empty());
}

#[test]
fn queued_instruction_is_named_when_no_post_woke_the_session() {
    assert_eq!(
        crate::activity::wake_text(&[], 1),
        "Woke for a queued instruction"
    );
}

#[test]
fn waking_dm_takes_precedence_and_queued_instructions_count_as_other_inputs() {
    let posts = [
        crate::activity::ClaimedPost {
            sender: "a service".to_owned(),
            surface: Surface::Feed,
            wake: false,
        },
        crate::activity::ClaimedPost {
            sender: "the owner".to_owned(),
            surface: Surface::Dm,
            wake: true,
        },
    ];
    assert_eq!(
        crate::activity::wake_text(&posts, 1),
        "Woke for a DM from the owner (+2 other inputs)"
    );
}

async fn settle_for_activity(state: &RoomsState, host: &FakeHost, room: &str, sid: &str) {
    wake::settle_active_turn(
        state,
        host,
        wake::SettleRequest {
            room_id: room.to_owned(),
            session_id: sid.to_owned(),
            turn_id: "waiting".to_owned(),
            outcome: dyna_room::types::TurnOutcome::Completed,
            cause: dyna_room::types::TurnCause::None,
            final_text: String::new(),
            error: String::new(),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn settlement_logs_one_wait_row_without_adding_a_feed_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    set_active_turn(&state, &host, room, sid, "waiting").await;
    host.add_resp_hold(sid, "shell_job", "j1", "build");
    for _ in 0..2 {
        settle_for_activity(&state, &host, room, sid).await;
    }
    assert_eq!(
        activities(&host),
        [
            json!({"session_id":sid,"kind":"activity","payload":{"text":"Turn ended · waiting for 1 background job result"}})
        ]
    );
    let feed = store::read_feed(&host, room, 0, None).await.unwrap();
    assert_eq!(
        feed.iter()
            .filter(|entry| entry.post.text.contains("waiting for"))
            .count(),
        1
    );
    assert!(
        feed.iter()
            .all(|entry| !entry.post.text.contains("Turn ended ·"))
    );
}

#[tokio::test]
async fn settlement_names_the_child_and_skips_turns_with_nothing_to_wait_for() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    set_active_turn(&state, &host, room, sid, "waiting").await;
    settle_for_activity(&state, &host, room, sid).await;
    assert!(activities(&host).is_empty());

    let child = start_child(&state, &host, room, "reviewer", sid).await;
    set_active_turn(&state, &host, room, &child.session.id, "reviewing").await;
    set_active_turn(&state, &host, room, sid, "waiting").await;
    settle_for_activity(&state, &host, room, sid).await;
    assert_eq!(
        activities(&host),
        [
            json!({"session_id":sid,"kind":"activity","payload":{"text":"Turn ended · waiting for child reviewer"}})
        ]
    );
}

#[tokio::test]
async fn wait_activity_append_failure_does_not_undo_settlement() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost {
        fail_activity: true,
        ..FakeHost::default()
    };
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    set_active_turn(&state, &host, room, sid, "waiting").await;
    host.add_resp_hold(sid, "shell_job", "j1", "build");
    settle_for_activity(&state, &host, room, sid).await;
    assert!(
        load_session(&state, &host, room, sid)
            .await
            .unwrap()
            .value
            .active_turn
            .is_none()
    );
    assert!(activities(&host).is_empty());
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
    );
}
