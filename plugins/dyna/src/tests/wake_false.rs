use dyna_room::types::{Conversation, PostCreated, ReplyChannel, TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;
use crate::interrupt::{self, InterruptReq};
use crate::models::{EntryDelivery, FeedEntry};
use crate::pending;
use crate::wake::SettleRequest;

async fn append_non_waking_owner_post(
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    id: &str,
    text: &str,
) -> u64 {
    let entry = FeedEntry {
        id: id.to_owned(),
        seq: 0,
        from: Principal::Owner,
        surface: Surface::Feed,
        post: PostCreated {
            text: text.to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery {
            to: Principal::session(session_id),
            surface: Surface::Feed,
            reply: ReplyChannel::none(),
            wake: false,
            immediate: true,
            meant_for: None,
            why: String::new(),
        }],
        end_turn: false,
        notice_kind: None,
        host_exported_paths: false,
        attachments: Vec::new(),
    };
    store::append_post(host, room_id, &entry).await.unwrap()
}

#[tokio::test]
async fn pre_model_ignores_non_waking_pending_delivery_and_next_turn_drains_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id;

    let quiet_seq = append_non_waking_owner_post(&host, &room_id, &sid, "ev_q", "quiet note").await;
    set_active_turn(&state, &host, &room_id, &sid, "turn_1").await;

    let step = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert!(!step.messages.iter().any(|m| m.visible));
    let rt = load_session(&state, &host, &room_id, &sid).await.unwrap().value;
    let quiet = rt.open_deliveries.iter().find(|d| d.seq == quiet_seq).unwrap();
    assert_eq!(quiet.state, DeliveryState::Pending);

    wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room_id.clone(),
            session_id: sid.clone(),
            turn_id: "turn_1".to_owned(),
            outcome: TurnOutcome::Completed,
            cause: TurnCause::None,
            final_text: "done".to_owned(),
            error: String::new(),
        },
    )
    .await
    .unwrap();

    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": &room_id, "text": "wake up", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 2,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "ok".to_owned(),
        },
        steps_executed: 1,
    }));
    wake::wake_session(&state, &host, &room_id, &sid).await.unwrap();
    let prompt = host.turn_reqs.lock().unwrap()[0].prompt.clone();
    assert!(prompt.contains("quiet note"));
    assert!(prompt.contains("wake up"));
}

#[tokio::test]
async fn interrupt_pending_ignores_non_waking_owner_delivery() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id;

    append_non_waking_owner_post(&host, &room_id, &sid, "ev_folded", "folded quiet").await;
    let folded = load_session(&state, &host, &room_id, &sid).await.unwrap();
    folded.save(&host).await.unwrap();
    drop(folded);

    let res = interrupt::interrupt_pending(
        &host,
        InterruptReq {
            session_id: sid.clone(),
            since_ms: None,
        },
    )
    .await
    .unwrap();
    assert!(res.from.is_none());

    append_non_waking_owner_post(&host, &room_id, &sid, "ev_unread", "unread quiet").await;
    let res = interrupt::interrupt_pending(
        &host,
        InterruptReq {
            session_id: sid.clone(),
            since_ms: None,
        },
    )
    .await
    .unwrap();
    assert!(res.from.is_none());

    let owner = pending::owner_pending(
        &host,
        dyna_room::api::OwnerPendingReq {
            room_id,
            session_id: sid,
        },
    )
    .await
    .unwrap();
    assert_eq!(owner.len(), 2);
}
