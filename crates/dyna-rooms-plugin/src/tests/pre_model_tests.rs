use super::*;

async fn worker_host() -> (RoomsState, FakeHost, String, String) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    (state, host, room_id, worker.session.id)
}

async fn runtime(host: &FakeHost, session_id: &str) -> crate::models::SessionRuntime {
    store::get_sess(host, session_id).await.unwrap().value
}

#[tokio::test]
async fn local_first_call_returns_context_and_records_delivery() {
    let (state, host, _, sid) = worker_host().await;
    let out = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(out.append.len(), 1);
    assert!(!out.append[0].visible);
    let rt = runtime(&host, &sid).await;
    assert_eq!(rt.last_context, out.append[0].content);
    let delivery = rt.last_pre_model.unwrap();
    assert_eq!((delivery.turn_id, delivery.step), (1, 1));
    assert_eq!(delivery.phase, PreModelPhase::BeforeStep);
    assert_eq!(delivery.append, out.append);
}

#[tokio::test]
async fn local_replay_of_same_step_returns_identical_append() {
    let (state, host, _, sid) = worker_host().await;
    let first = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    let before = runtime(&host, &sid).await;
    host.add_resp_hold(&sid, "shell_job", "job1", "cargo test");
    let replay = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(replay.append, first.append);
    let after = runtime(&host, &sid).await;
    assert_eq!(after.last_context, before.last_context);
    assert_eq!(after.last_pre_model, before.last_pre_model);
}

#[tokio::test]
async fn local_new_step_with_unchanged_context_returns_nothing() {
    let (state, host, _, sid) = worker_host().await;
    let first = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    let next = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new()))
        .await
        .unwrap();
    assert!(next.append.is_empty());
    let delivery = runtime(&host, &sid).await.last_pre_model.unwrap();
    assert_eq!(delivery.append, first.append);
    assert_eq!(delivery.step, 1);
}

#[tokio::test]
async fn local_before_finish_is_skipped() {
    let (state, host, _, sid) = worker_host().await;
    let mut finish = pre_model_payload(sid.clone(), 1, 1, Vec::new());
    finish.phase = PreModelPhase::BeforeFinish;
    let out = pre_model::on_pre_model_local(&state, &host, finish).await.unwrap();
    assert!(out.append.is_empty());
    let rt = runtime(&host, &sid).await;
    assert!(rt.last_pre_model.is_none());
    assert!(rt.last_context.is_empty());
}

#[tokio::test]
async fn bridge_claims_steers_once_and_replays_them_for_the_same_step() {
    let (state, host, room_id, sid) = worker_host().await;
    set_active_turn(&host, &sid, "turn_1").await;
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    let first = pre_model::on_pre_model_bridge(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(first.append.len(), 2);
    assert_eq!(first.append[1].content, "change direction");
    let replay = pre_model::on_pre_model_bridge(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(replay.append, first.append);
    let rt = runtime(&host, &sid).await;
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Taken);
    let next = pre_model::on_pre_model_bridge(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new()))
        .await
        .unwrap();
    assert!(next.append.is_empty());
}

#[test]
fn pre_model_payload_has_no_kv_ops() {
    let payload = pre_model_payload("s1".to_owned(), 1, 1, Vec::new());
    let json = serde_json::to_value(&payload).unwrap();
    assert!(json.get("kv_ops").is_none());
}
