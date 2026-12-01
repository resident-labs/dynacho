use dyna_room::types::{Conversation, PostCreated, TurnCause, TurnOutcome};

use super::*;
use crate::models::FeedEntry;
use crate::wake::SettleRequest;

#[tokio::test]
async fn failed_turn_with_local_steer_does_not_immediately_rewake_in_loop() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "start"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "t1").await;
    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "late"}))
        .await
        .unwrap();
    pre_model::on_pre_model_local(&state, &host, pre_model_payload(root_id.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room_id.clone(),
            session_id: root_id.clone(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: "max steps".to_owned(),
        },
    )
    .await
    .unwrap();

    let rt = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    let pending: Vec<(bool, bool)> = rt
        .open_deliveries
        .iter()
        .filter(|d| d.state == DeliveryState::Pending && d.surface == Surface::Feed)
        .map(|d| (d.wake, d.steered))
        .collect();
    assert_eq!(pending, vec![(false, false), (false, false)]);
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!wakes.iter().any(|(_, sid)| sid == root_id));
}

#[tokio::test]
async fn failed_turn_with_sent_steer_does_not_immediately_rewake_in_loop() {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("box".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let started: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({"room_id": room_id, "name": "worker", "parent": &created.root_session.id, "profile": "test", "host": "box1"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid = started.session.id;

    set_active_turn(&state, &host, room_id, &sid, "t1").await;
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room_id.clone(),
            session_id: sid.clone(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: "provider error".to_owned(),
        },
    )
    .await
    .unwrap();

    let rt = load_session(&state, &host, room_id, &sid).await.unwrap().value;
    assert_eq!(rt.open_deliveries.len(), 1);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Pending);
    assert!(!rt.open_deliveries[0].wake);
    assert!(!rt.open_deliveries[0].steered);
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!wakes.iter().any(|(_, id)| id == &sid));
}

async fn settle_completed(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str, turn_id: &str) {
    wake::settle_active_turn(
        state,
        host,
        SettleRequest {
            room_id: room_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            outcome: TurnOutcome::Completed,
            cause: TurnCause::None,
            final_text: "done".to_owned(),
            error: String::new(),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_turn_that_only_started_a_child_recovers_as_unposted() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "t_kid").await;
    let started = tool_call(
        &state,
        &host,
        root_id,
        "session",
        json!({"action": "start", "name": "kid", "profile": "test", "brief": "go"}),
    )
    .await;
    assert!(started.ok);

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();

    assert_eq!(recovered, 1);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|e| e.from == Principal::Engine && e.post.text.contains("Continue your open work")));
}

#[tokio::test]
async fn settle_retried_after_the_reply_was_written_does_not_append_it_again() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "t_dup").await;
    let written = FeedEntry {
        id: "t_dup_0".to_owned(),
        seq: 0,
        from: Principal::session(root_id),
        surface: Surface::Session,
        post: PostCreated {
            text: "earlier attempt".to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::Owner],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: 1,
        deliveries: Vec::new(),
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    store::append_post(&host, room_id, &written).await.unwrap();

    settle_completed(&state, &host, room_id, root_id, "t_dup").await;

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(feed.iter().filter(|e| e.id == "t_dup_0").count(), 1);
}

#[tokio::test]
async fn settle_appends_the_reply_when_the_turn_posted_elsewhere() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let lead = start_child(&state, &host, room_id, "lead", root_id).await;
    let _peer = start_child(&state, &host, room_id, "peer", root_id).await;

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "hello", "mentions": ["@lead"]}),
    )
    .await
    .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, &lead.session.id, "t_post").await;
    let post_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(&lead.session.id),
        surface: Surface::Feed,
        req: PostReq {
            text: "fyi".to_owned(),
            mentions: vec!["@peer".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, post_in).await.unwrap();

    settle_completed(&state, &host, room_id, &lead.session.id, "t_post").await;

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(feed.iter().filter(|e| e.id == "t_post_0").count(), 1);
}
