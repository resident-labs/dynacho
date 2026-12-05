use dyna_room::types::{Conversation, Delivery, PostCreated, ReplyChannel, ReplyKind};

use super::*;
use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery as HandoffDelivery};
use crate::models::EntryDelivery;
use crate::turn_settlement::{self, PendingSettlement};

const BRIEF: &str = "review the pull request";

async fn start_briefed_child(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    parent_id: &str,
    runtime: Option<&str>,
) -> String {
    let started: StartSessionRes = decode(
        owner_call(
            state,
            host,
            "owner_start_session",
            json!({
                "room_id": room_id,
                "name": "worker",
                "parent": parent_id,
                "profile": "test",
                "runtime": runtime,
                "goal": "review",
                "done_when": "reviewed",
                "brief": BRIEF,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    started.session.id
}

async fn brief_deliveries(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
) -> Vec<Delivery> {
    load_session(state, host, room_id, session_id)
        .await
        .unwrap()
        .value
        .open_deliveries
        .into_iter()
        .filter(|d| d.surface == Surface::Session)
        .collect()
}

async fn append_session_result(host: &FakeHost, room_id: &str, to: &str, from: &str, text: &str) {
    let entry = FeedEntry {
        id: "evt_session_result".to_owned(),
        seq: 0,
        from: Principal::session(from.to_owned()),
        surface: Surface::Session,
        post: PostCreated {
            text: text.to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(to.to_owned())],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::wake(
            to,
            Surface::Session,
            ReplyChannel {
                kind: ReplyKind::Final,
                target: Some(Principal::Owner),
                home: Conversation::Feed,
                reply_to: String::new(),
            },
        )],
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    store::append_post(host, room_id, &entry).await.unwrap();
}

async fn next_turn_claims_the_brief_once(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    sid: &str,
) {
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.to_owned(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "reviewed".to_owned(),
        },
    }));
    owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id": room_id, "session_id": sid, "text": "status?"}),
    )
    .await
    .unwrap();
    wake::wake_session(state, host, room_id, sid).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    let prompt = &turns.last().unwrap().prompt;
    assert_eq!(prompt.matches(BRIEF).count(), 1, "{prompt}");
}

#[tokio::test]
async fn workspace_failure_keeps_a_start_brief_for_the_next_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let sid = start_briefed_child(&state, &host, room, root, Some("incus-a")).await;
    *host.sandbox_not_ready.lock().unwrap() = true;
    host.wakes.lock().unwrap().clear();

    wake::wake_session(&state, &host, room, &sid).await.unwrap();

    let runtime = load_session(&state, &host, room, &sid).await.unwrap().value;
    assert!(runtime.active_turn.is_none());
    let brief = brief_deliveries(&state, &host, room, &sid).await;
    assert_eq!(brief.len(), 1);
    assert_eq!(brief[0].state, DeliveryState::Pending);
    assert_eq!(brief[0].turn, None);
    let wakes = host.wakes.lock().unwrap().clone();
    assert!(!wakes.iter().any(|(_, id)| id == &sid));

    *host.sandbox_not_ready.lock().unwrap() = false;
    next_turn_claims_the_brief_once(&state, &host, room, &sid).await;
}

#[tokio::test]
async fn a_failed_run_turn_on_a_route_without_an_admission_row_keeps_the_brief_consumed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let sid = start_briefed_child(&state, &host, room, root, None).await;
    *host.handoff_checkpoint.lock().unwrap() = Some(
        decode(json!({
            "session_id": sid.clone(), "turn_id": 0, "step": 0, "max_steps": 10,
            "phase": LoopPhase::PendingModel,
            "messages": [], "model_config": {"provider": "test", "model": "test", "account_id": ""}
        }))
        .unwrap(),
    );
    host.turn_results
        .lock()
        .unwrap()
        .push_back(Err(HostError::new(
            "acp_closed",
            "the runtime closed while the turn was running",
        )));

    wake::wake_session(&state, &host, room, &sid).await.unwrap();

    let brief = brief_deliveries(&state, &host, room, &sid).await;
    assert_eq!(brief.len(), 1);
    assert_eq!(brief[0].state, DeliveryState::Read);
    assert!(brief[0].turn.is_some());

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "carrying on".to_owned(),
        },
    }));
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": "status?"}),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, room, &sid).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    assert!(!turns.last().unwrap().prompt.contains(BRIEF));
}

#[tokio::test]
async fn a_failed_turn_that_recorded_its_input_does_not_redeliver_the_brief() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let sid = start_briefed_child(&state, &host, room, root, None).await;
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Failed {
            error: "max steps exceeded".to_owned(),
        },
    }));

    wake::wake_session(&state, &host, room, &sid).await.unwrap();

    let brief = brief_deliveries(&state, &host, room, &sid).await;
    assert_eq!(brief.len(), 1);
    assert_eq!(brief[0].state, DeliveryState::Read);

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "carrying on".to_owned(),
        },
    }));
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": "status?"}),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, room, &sid).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 2);
    assert!(!turns[1].prompt.contains(BRIEF), "{}", turns[1].prompt);
}

#[tokio::test]
async fn an_unconfirmed_start_brief_is_consumed_and_never_resent() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, root) = (&created.room.id, &created.root_session.id);
    let sid = start_briefed_child(&state, &host, room, root, None).await;
    claim_pending_as_orphan(&state, &host, room, &sid, "t1").await;
    handoff_state::save(
        &host,
        &sid,
        &AdmittedTurn {
            binding: BoundModel {
                provider: "test".into(),
                model: "m".into(),
                account: "acc".into(),
                reasoning: None,
                runtime: None,
            },
            room_turn_id: "t1".into(),
            loop_turn_id: 3,
            route_provider: "test".into(),
            route_model: "m".into(),
            delivery: HandoffDelivery::Pending,
            had_prefix: false,
            acp_direct_tool: None,
        },
    )
    .await
    .unwrap();

    let pending = PendingSettlement::failed("the turn could not run".to_owned());
    turn_settlement::settle(&state, &host, (room.as_str(), sid.as_str(), "t1"), pending)
        .await
        .unwrap();

    let brief = brief_deliveries(&state, &host, room, &sid).await;
    assert_eq!(brief.len(), 1);
    assert_eq!(brief[0].state, DeliveryState::Read);

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "carrying on".to_owned(),
        },
    }));
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room, "session_id": sid, "text": "status?"}),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, room, &sid).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    assert!(!turns.last().unwrap().prompt.contains(BRIEF));
}

async fn a_completed_turn_leaves_a_checkpoint_without_an_admission_row(
    state: &RoomsState,
    host: &FakeHost,
    room: &str,
    root: &str,
) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({"room_id": room, "session_id": root, "text": "status?"}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: root.to_owned(),
        turn_id: 1,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
    }));
    wake::wake_session(state, host, room, root).await.unwrap();
    *host.handoff_checkpoint.lock().unwrap() = Some(
        decode(json!({
            "session_id": root, "turn_id": 1, "step": 1, "max_steps": 10,
            "phase": LoopPhase::Completed { answer: "ok".to_owned() },
            "messages": [], "model_config": {"provider": "test", "model": "test", "account_id": ""}
        }))
        .unwrap(),
    );
    store::del_kv(host, store::NS_SESS, &format!("last_binding/{root}"))
        .await
        .unwrap();
    host.wakes.lock().unwrap().clear();
}

#[tokio::test]
async fn a_positive_checkpoint_from_an_earlier_turn_does_not_consume_a_woken_child_result() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({"name": "checkpoint", "root_profile": "test", "runtime": "incus-a"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, &host, room, "worker", root).await;
    let result = "the review is finished";
    a_completed_turn_leaves_a_checkpoint_without_an_admission_row(&state, &host, room, root).await;

    append_session_result(&host, room, root, &child.session.id, result).await;
    *host.sandbox_not_ready.lock().unwrap() = true;
    wake::wake_session(&state, &host, room, root).await.unwrap();
    *host.sandbox_not_ready.lock().unwrap() = false;

    let kept = brief_deliveries(&state, &host, room, root).await;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].state, DeliveryState::Pending);
    assert_eq!(kept[0].turn, None);

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: root.clone(),
        turn_id: 2,
        step: 1,
        steps_executed: 1,
        phase: LoopPhase::Completed {
            answer: "noted".to_owned(),
        },
    }));
    owner_call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room, "session_id": root, "text": "status?"}),
    )
    .await
    .unwrap();
    wake::wake_session(&state, &host, room, root).await.unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    let prompt = &turns.last().unwrap().prompt;
    assert_eq!(prompt.matches(result).count(), 1, "{prompt}");
}

#[tokio::test]
async fn a_resumed_turn_whose_workspace_fails_keeps_its_input_consumed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created: CreateRoomRes = decode(
        owner_call(
            &state,
            &host,
            "create_room",
            json!({"name": "resume", "root_profile": "test", "runtime": "incus-a"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let (room, root) = (&created.room.id, &created.root_session.id);
    let child = start_child(&state, &host, room, "worker", root).await;
    append_session_result(
        &host,
        room,
        root,
        &child.session.id,
        "the review is finished",
    )
    .await;
    claim_pending_as_orphan(&state, &host, room, root, "t1").await;
    {
        let mut runtime = load_session(&state, &host, room, root).await.unwrap();
        runtime.value.active_turn.as_mut().unwrap().parked = true;
        runtime.save(&host).await.unwrap();
    }
    *host.sandbox_not_ready.lock().unwrap() = true;

    wake::wake_session(&state, &host, room, root).await.unwrap();

    assert!(host.resume_reqs.lock().unwrap().is_empty());
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    let kept = brief_deliveries(&state, &host, room, root).await;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].state, DeliveryState::Read);
    assert_eq!(kept[0].turn.as_deref(), Some("t1"));
}
