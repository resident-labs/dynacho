use dyna_room::types::{Delivery, TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;
use crate::wake::SettleRequest;

async fn box_worker() -> (RoomsState, FakeHost, String, String) {
    let state = RoomsState::new(RoomsConfig {
        remote_runtime: Some("box".to_owned()),
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let started: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({"room_id": &room_id, "name": "worker", "parent": &created.root_session.id, "profile": "test", "host": "box1"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    (state, host, room_id, started.session.id)
}

async fn steer_active(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str, turn: &str) {
    set_active_turn(state, host, room_id, sid, turn).await;
    owner_call(
        state,
        host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
}

async fn step(state: &RoomsState, host: &FakeHost, sid: &str, at: (u64, u32)) -> Vec<String> {
    let payload = pre_model_payload(sid.to_owned(), at.0, at.1, Vec::new());
    let out = pre_model::on_pre_model_local(state, host, payload).await.unwrap();
    out.messages
        .into_iter()
        .filter(|m| m.visible)
        .map(|m| m.content)
        .collect()
}

async fn applied(state: &RoomsState, host: &FakeHost, sid: &str, at: (u64, u32)) {
    let event = json!({"session_id": sid, "turn_id": at.0, "step": at.1});
    pre_model::on_applied(state, host, event).await.unwrap();
}

async fn delivery(state: &RoomsState, host: &FakeHost, ids: (&str, &str)) -> Delivery {
    let rt = load_session(state, host, ids.0, ids.1).await.unwrap().value;
    assert_eq!(rt.open_deliveries.len(), 1);
    rt.open_deliveries[0].clone()
}

async fn settle(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    turn: (&str, TurnOutcome),
) {
    let req = SettleRequest {
        room_id: ids.0.to_owned(),
        session_id: ids.1.to_owned(),
        turn_id: turn.0.to_owned(),
        outcome: turn.1,
        cause: TurnCause::None,
        final_text: "done".to_owned(),
        error: String::new(),
    };
    wake::settle_active_turn(state, host, req).await.unwrap();
}

fn wakes_of(host: &FakeHost, sid: &str) -> usize {
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner());
    wakes.iter().filter(|(_, s)| s == sid).count()
}

const FRAMED_STEER: &str = "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nchange direction";

#[tokio::test]
async fn a_steer_whose_answer_was_lost_is_sent_again_until_applied() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    assert_eq!(step(&state, &host, &sid, (1, 1)).await, [FRAMED_STEER]);
    let sent = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(sent.state, DeliveryState::Sent { turn_id: 1, step: 1 });
    assert_eq!(step(&state, &host, &sid, (1, 2)).await, [FRAMED_STEER]);
    let again = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(again.state, DeliveryState::Sent { turn_id: 1, step: 2 });
    applied(&state, &host, &sid, (1, 2)).await;
    let taken = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(taken.state, DeliveryState::Taken);
    assert!(step(&state, &host, &sid, (1, 3)).await.is_empty());
}

#[tokio::test]
async fn an_acknowledgement_of_an_earlier_step_leaves_the_later_steer_sent() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 2)).await;
    applied(&state, &host, &sid, (1, 1)).await;
    let kept = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(kept.state, DeliveryState::Sent { turn_id: 1, step: 2 });
}

#[tokio::test]
async fn an_unacknowledged_steer_of_a_finished_turn_goes_out_at_the_next_turns_first_step() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 3)).await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    settle(&state, &host, (&room_id, &sid), ("turn_1", TurnOutcome::Completed)).await;
    let left = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(left.state, DeliveryState::Sent { turn_id: 1, step: 3 });
    assert_eq!(wakes_of(&host, &sid), 0);
    set_active_turn(&state, &host, &room_id, &sid, "turn_2").await;
    assert_eq!(
        step(&state, &host, &sid, (2, 1)).await,
        ["[Dyna] From the owner, in the room feed. No reply is delivered.\n\nchange direction"]
    );
    applied(&state, &host, &sid, (2, 1)).await;
    let taken = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(taken.state, DeliveryState::Taken);
    assert!(step(&state, &host, &sid, (2, 2)).await.is_empty());
}

#[tokio::test]
async fn a_call_without_applied_acknowledges_everything_before_it() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 4)).await;
    applied(&state, &host, &sid, (1, u32::MAX)).await;
    let taken = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(taken.state, DeliveryState::Taken);
}

#[tokio::test]
async fn a_host_session_claims_its_steer_taken_and_never_sends_it_again() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    assert_eq!(step(&state, &host, &sid, (1, 1)).await, [FRAMED_STEER]);
    let taken = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(taken.state, DeliveryState::Taken);
    assert!(step(&state, &host, &sid, (1, 2)).await.is_empty());
}

#[tokio::test]
async fn a_failed_turn_returns_its_unacknowledged_steer_to_pending_without_a_wake() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 1)).await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    settle(&state, &host, (&room_id, &sid), ("turn_1", TurnOutcome::Failed)).await;
    let back = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(back.state, DeliveryState::Pending);
    assert!(!back.wake);
    assert_eq!(wakes_of(&host, &sid), 0);
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": &room_id, "text": "retry now", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: sid.clone(),
            turn_id: 2,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "ok".to_owned(),
            },
            steps_executed: 1,
        }));
    wake::wake_session(&state, &host, &room_id, &sid).await.unwrap();
    let reqs = host.turn_reqs.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].prompt.contains("change direction"));
    assert!(reqs[0].prompt.contains("retry now"));
}

#[tokio::test]
async fn a_stopped_turn_returns_its_unacknowledged_steer_to_pending_without_a_wake() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 1)).await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    settle(&state, &host, (&room_id, &sid), ("turn_1", TurnOutcome::Stopped)).await;
    let back = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(back.state, DeliveryState::Pending);
    assert!(!back.wake);
    assert_eq!(wakes_of(&host, &sid), 0);
}

#[tokio::test]
async fn a_final_step_steer_acknowledged_in_the_next_turn_is_read_and_not_sent_again() {
    let (state, host, room_id, sid) = box_worker().await;
    steer_active(&state, &host, &room_id, &sid, "turn_1").await;
    step(&state, &host, &sid, (1, 3)).await;
    settle(&state, &host, (&room_id, &sid), ("turn_1", TurnOutcome::Completed)).await;
    set_active_turn(&state, &host, &room_id, &sid, "turn_2").await;
    applied(&state, &host, &sid, (1, 3)).await;
    let read = delivery(&state, &host, (&room_id, &sid)).await;
    assert_eq!(read.state, DeliveryState::Read);
    assert!(step(&state, &host, &sid, (2, 1)).await.is_empty());
}
