use dyna_room::types::{TurnCause, TurnOutcome};

use super::*;
use crate::wake::SettleRequest;

#[tokio::test]
async fn failed_turn_wakes_for_a_steer_the_model_may_not_have_seen_but_not_for_its_own_input() {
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
    wake::steer_local_session(&state, &host, room_id, root_id).await.unwrap();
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
    assert_eq!(pending.iter().filter(|(wake, _)| !wake).count(), 1);
    assert_eq!(pending.iter().filter(|(wake, steered)| *wake && !steered).count(), 1);
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(wakes.iter().filter(|(_, sid)| sid == root_id).count(), 1);
}
