use std::time::Duration;

use dyna_room::types::{Conversation, TurnOutcome};

use super::*;
use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery as HandoffDelivery};
use crate::turn_settlement::{self, PendingSettlement};

#[tokio::test]
async fn next_tick_restores_terminal_checkpoint_after_first_rooms_save_fails() {
    let host = FakeHost::default();
    let state = RoomsState::new(RoomsConfig::default());
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id":room,"session_id":sid,"text":"A"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
    terminal_checkpoint(&host, sid, "t1", 42, "Recovered exact result.").await;
    let ids = (room.as_str(), sid.as_str(), "t1");
    *host.fail_put.lock().unwrap() = Some(store::NS_SESS.to_owned());
    let pending = PendingSettlement {
        outcome: TurnOutcome::Completed,
        final_text: "Recovered exact result.".into(),
        error: String::new(),
        input_recorded: true,
        deferred_pre_dispatch: false,
        retry_steers: Vec::new(),
        log_cursor: None,
    };
    assert_eq!(
        turn_settlement::settle(&state, &host, ids, pending)
            .await
            .unwrap_err()
            .code,
        "put_failed"
    );
    let active = load_session(&state, &host, room, sid)
        .await
        .unwrap()
        .value
        .active_turn
        .unwrap();
    assert!(!active.parked && active.settlement.is_none());

    drop(state);
    let restarted = RoomsState::new(RoomsConfig::default());
    host.wakes.lock().unwrap().clear();
    wake::on_tick(&restarted, &host).await;
    assert_eq!(*host.wakes.lock().unwrap(), [(room.clone(), sid.clone())]);
    wake::wake_session(&restarted, &host, room, sid)
        .await
        .unwrap();
    wake::wake_session(&restarted, &host, room, sid)
        .await
        .unwrap();
    assert_recovered_result(&host, room, sid).await;
}

async fn assert_recovered_result(host: &FakeHost, room: &str, sid: &str) {
    let replies = store::read_feed(host, room, 0, None).await.unwrap();
    let answers: Vec<_> = replies
        .iter()
        .filter(|entry| entry.from.session_id() == Some(sid))
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].post.text, "Recovered exact result.");
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert_eq!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
            .count(),
        1
    );
}

pub(super) async fn terminal_checkpoint(
    host: &FakeHost,
    sid: &str,
    turn: &str,
    loop_turn_id: u64,
    answer: &str,
) {
    handoff_state::save(
        host,
        sid,
        &AdmittedTurn {
            binding: BoundModel {
                provider: "api".into(),
                model: "m".into(),
                account: "a".into(),
                reasoning: None,
                runtime: None,
            },
            room_turn_id: turn.into(),
            loop_turn_id,
            route_provider: "api".into(),
            route_model: "m".into(),
            acp_direct_tool: None,
            delivery: HandoffDelivery::Pending,
            had_prefix: false,
        },
    )
    .await
    .unwrap();
    *host.handoff_checkpoint.lock().unwrap() = Some(
        decode(json!({
            "session_id":sid, "turn_id":loop_turn_id, "step":1, "max_steps":10,
            "phase":LoopPhase::Completed {answer:answer.into()},
            "messages":[], "model_config":{"provider":"api", "model":"m", "account_id":"a"}
        }))
        .unwrap(),
    );
}

#[tokio::test]
async fn a_second_wake_cannot_settle_a_live_executor_between_slices() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
    host.wakes.lock().unwrap().clear();
    let executor = state
        .gate(&format!("wake_executor/{sid}"))
        .hold_owned()
        .await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(10),
            wake::wake_session(&state, &host, room, sid)
        )
        .await
        .is_err()
    );
    wake::on_tick(&state, &host).await;
    assert!(host.wakes.lock().unwrap().is_empty());
    assert!(
        load_session(&state, &host, room, sid)
            .await
            .unwrap()
            .value
            .active_turn
            .is_some()
    );
    assert!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .all(|(topic, _)| topic != TOPIC_SESSION_TURN_SETTLED)
    );
    drop(executor);
}

#[tokio::test]
async fn workspace_failure_on_a_parked_turn_pays_its_dm_without_replaying_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({
                "name":"workspace parked", "root_profile":"test"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room, sid) = (&created.room.id, &created.root_session.id);
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id":room,"session_id":sid,"text":"old input A"}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
    {
        let mut runtime = load_session(&state, &host, room, sid).await.unwrap();
        runtime.value.active_turn.as_mut().unwrap().parked = true;
        runtime.save(&host).await.unwrap();
    }
    host.turn_results
        .lock()
        .unwrap()
        .push_back(Err(HostError::new("unavailable", "sandbox is not ready")));
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id":room,"text":"new input B"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "Answer to B.".into(),
        },
    }));
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_parked_failure_settled(&host, room, sid).await;
}

async fn assert_parked_failure_settled(host: &FakeHost, room: &str, sid: &str) {
    assert_eq!(host.resume_reqs.lock().unwrap().len(), 1);
    {
        let turns = host.turn_reqs.lock().unwrap();
        assert_eq!(turns.len(), 1);
        assert!(turns[0].prompt.contains("new input B"));
        assert!(!turns[0].prompt.contains("old input A"));
    }
    let feed = store::read_feed(host, room, 0, None).await.unwrap();
    let replies: Vec<_> = feed
        .iter()
        .filter(|entry| entry.from.session_id() == Some(sid))
        .collect();
    assert_eq!(replies.len(), 2);
    assert!(matches!(replies[0].post.home, Conversation::Dm { .. }));
    assert!(replies[0].post.text.contains("sandbox is not ready"));
    assert_eq!(replies[1].post.home, Conversation::Feed);
    assert_eq!(replies[1].post.text, "Answer to B.");
}

#[tokio::test]
async fn unknown_orphan_emits_one_failure_for_its_original_turn_and_keeps_the_dm_owed() {
    for wrong_checkpoint in [false, true] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        let (room, sid) = (&created.room.id, &created.root_session.id);
        owner_call(
            &state,
            &host,
            "owner_dm",
            json!({"room_id":room,"session_id":sid,"text":"never replay A"}),
        )
        .await
        .unwrap();
        claim_pending_as_orphan(&state, &host, room, sid, "t1").await;
        if wrong_checkpoint {
            terminal_checkpoint(&host, sid, "t1", 42, "Recovered exact result.").await;
            host.handoff_checkpoint
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .turn_id = 41;
        }
        owner_call(
            &state,
            &host,
            "owner_set_paused",
            json!({"room_id":room,"paused":true}),
        )
        .await
        .unwrap();
        wake::wake_session(&state, &host, room, sid).await.unwrap();
        wake::wake_session(&state, &host, room, sid).await.unwrap();
        assert_unknown_settlement(&state, &host, room, sid).await;
    }
}

async fn assert_unknown_settlement(state: &RoomsState, host: &FakeHost, room: &str, sid: &str) {
    let runtime = load_session(state, host, room, sid).await.unwrap().value;
    assert!(runtime.active_turn.is_none());
    assert_eq!(runtime.replies_owed.len(), 1);
    assert_eq!(runtime.open_deliveries[0].state, DeliveryState::Read);
    let feed = store::read_feed(host, room, 0, None).await.unwrap();
    assert_eq!(
        feed.iter()
            .filter(|entry| entry.post.text.contains("was not submitted again"))
            .count(),
        1
    );
    assert!(
        feed.iter()
            .all(|entry| entry.from.session_id() != Some(sid))
    );
    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    let events = host.events.lock().unwrap();
    let settled: Vec<_> = events
        .iter()
        .filter(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED)
        .collect();
    assert_eq!(settled.len(), 1);
    let (_, event) = settled[0];
    assert_eq!(event["session_id"], sid);
    assert_eq!(event["turn_id"], "t1");
    assert_eq!(event["outcome"], "failed");
    assert!(
        event["error"]
            .as_str()
            .unwrap()
            .contains("was not submitted again")
    );
}
