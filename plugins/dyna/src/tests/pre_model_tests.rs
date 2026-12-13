use super::*;
use nacho_contracts::agent::PreModelContinuation;

async fn worker_host() -> (RoomsState, FakeHost, String, String) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    (state, host, room_id, worker.session.id)
}

async fn runtime(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
) -> crate::models::SessionRuntime {
    load_session(state, host, room_id, session_id).await.unwrap().value
}

#[tokio::test]
async fn local_first_call_returns_context_and_records_delivery() {
    let (state, host, room_id, sid) = worker_host().await;
    let out = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(out.messages.len(), 1);
    assert!(!out.messages[0].visible);
    let rt = runtime(&state, &host, &room_id, &sid).await;
    assert_eq!(rt.last_context, out.messages[0].content);
    let delivery = rt.pre_model_cache.unwrap();
    assert_eq!((delivery.turn_id, delivery.step), (1, 1));
    assert_eq!(delivery.append, out.messages);
}

#[tokio::test]
async fn local_replay_of_same_step_returns_identical_append() {
    let (state, host, room_id, sid) = worker_host().await;
    let first = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    let before = runtime(&state, &host, &room_id, &sid).await;
    host.add_resp_hold(&sid, "shell_job", "job1", "cargo test");
    let replay = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(replay.messages, first.messages);
    let after = runtime(&state, &host, &room_id, &sid).await;
    assert_eq!(after.last_context, before.last_context);
    assert_eq!(after.pre_model_cache, before.pre_model_cache);
}

#[tokio::test]
async fn legacy_cache_replays_text_and_context_without_refs_or_a_new_claim() {
    let (state, host, room, sid) = worker_host().await;
    set_active_turn(&state, &host, &room, &sid, "turn_1").await;
    owner_call(&state, &host, "owner_dm", json!({
        "room_id":room, "session_id":sid, "text":"still pending",
    })).await.unwrap();
    let mut stored = encode(&runtime(&state, &host, &room, &sid).await).unwrap();
    let unverified = json!({"id":"legacy", "name":"shot.png", "mime_type":"image/png", "size_bytes":1});
    stored["pre_model_cache"] = json!({"turn_id":1, "step":3, "append":[
        {"content":"old context", "visible":false, "continuation":"context_only", "attachments":[unverified]},
        {"content":"already claimed", "expire_on_compact":true, "attachments":[unverified]}
    ]});
    store::put_kv(&host, store::NS_SESS, &store::sess_key(&sid), &stored).await.unwrap();
    let out = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 3, Vec::new()))
        .await.unwrap();
    assert_eq!((out.turn_id, out.step), (1, 3));
    assert_eq!(json!(out.messages), json!([
        {"content":"old context", "visible":false, "continuation":"context_only"},
        {"content":"already claimed", "visible":true, "expire_on_compact":true}
    ]));
    let after: Value = store::get_kv(&host, store::NS_SESS, &store::sess_key(&sid)).await.unwrap().unwrap();
    assert_eq!(after, stored);
}

#[tokio::test]
async fn local_new_step_with_unchanged_context_returns_nothing() {
    let (state, host, room_id, sid) = worker_host().await;
    let first = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    let next = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new()))
        .await
        .unwrap();
    assert!(next.messages.is_empty());
    let delivery = runtime(&state, &host, &room_id, &sid).await.pre_model_cache.unwrap();
    assert_eq!(delivery.append, first.messages);
    assert_eq!(delivery.step, 1);
}

#[tokio::test]
async fn local_hook_claims_steers_once_and_replays_them_for_the_same_step() {
    let (state, host, room_id, sid) = worker_host().await;
    set_active_turn(&state, &host, &room_id, &sid, "turn_1").await;
    owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    let first = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(first.messages.len(), 2);
    assert_eq!(first.messages[0].continuation, PreModelContinuation::ContextOnly);
    assert_eq!(first.messages[1].continuation, PreModelContinuation::FollowUp);
    assert_eq!(
        first.messages[1].content,
        "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nchange direction"
    );
    let replay = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new()))
        .await
        .unwrap();
    assert_eq!(replay.messages, first.messages);
    let rt = runtime(&state, &host, &room_id, &sid).await;
    assert_eq!(rt.pre_model_cache.unwrap().append, replay.messages);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Taken);
    let next = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new()))
        .await
        .unwrap();
    assert!(next.messages.is_empty());
}

#[tokio::test]
async fn a_saved_link_delivery_and_its_cached_input_are_not_replayed_on_upgrade() {
    let (state, host, room_id, sid) = worker_host().await;
    set_active_turn(&state, &host, &room_id, &sid, "turn_1").await;
    owner_call(&state, &host, "owner_dm", json!({
        "room_id":room_id, "session_id":sid, "text":"old link input",
    })).await.unwrap();
    let mut stored = encode(&runtime(&state, &host, &room_id, &sid).await).unwrap();
    stored["open_deliveries"][0]["state"] = json!({"sent":{"turn_id":1,"step":1}});
    stored["open_deliveries"][0]["turn"] = json!("turn_1");
    stored["last_pre_model"] = json!({
        "turn_id":1, "step":1, "append":[{"content":"old link input","visible":true}],
    });
    store::put_kv(&host, store::NS_SESS, &store::sess_key(&sid), &stored)
        .await.unwrap();

    let rt = runtime(&state, &host, &room_id, &sid).await;
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Closed);
    assert!(rt.pre_model_cache.is_none());
    let payload = pre_model_payload(sid, 1, 1, Vec::new());
    let next = pre_model::on_pre_model_local(&state, &host, payload).await.unwrap();
    assert!(next.messages.iter().all(|message| !message.visible));
}

#[test]
fn pre_model_payload_has_no_kv_ops() {
    let payload = pre_model_payload("s1".to_owned(), 1, 1, Vec::new());
    let json = serde_json::to_value(&payload).unwrap();
    assert!(json.get("kv_ops").is_none());
}

#[tokio::test]
async fn live_context_ends_with_the_turn_start_in_utc_and_owner_time() {
    let state = RoomsState::new(RoomsConfig {
        owner_utc_offset_minutes: -360,
        ..RoomsConfig::default()
    });
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let worker = start_child(&state, &host, &room_id, "worker", &created.root_session.id).await;
    let sid = worker.session.id.clone();
    let mut rt = load_session(&state, &host, &room_id, &sid).await.unwrap();
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: "turn_1".to_owned(),
        started_at_ms: 1_796_027_865_000,
        start_feed_seq: 0,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(&host).await.unwrap();
    drop(rt);
    let first = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    let live = &first.messages[0].content;
    assert!(live.starts_with("Contacts: you=worker"));
    assert!(live.ends_with("\nTurn started: 2026-11-30 08:37 UTC (02:37 owner time)."));
    let next =
        pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid, 1, 2, Vec::new()))
            .await
            .unwrap();
    assert!(next.messages.is_empty());
}

async fn seed_acp_turn(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    sid: &str,
    (room_turn, loop_turn): (&str, u64),
) {
    use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery};

    set_active_turn(state, host, room_id, sid, room_turn).await;
    handoff_state::save(
        host,
        sid,
        &AdmittedTurn {
            binding: BoundModel {
                provider: "mistral-vibe".into(),
                model: "default".into(),
                account: "acct".into(),
                reasoning: None,
                runtime: Some("agent-cli".into()),
            },
            room_turn_id: room_turn.into(),
            loop_turn_id: loop_turn,
            route_provider: "mistral-vibe".into(),
            route_model: "default".into(),
            acp_direct_tool: None,
            delivery: Delivery::Pending,
            had_prefix: false,
        },
    )
    .await
    .unwrap();
}

async fn send_dm(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str, text: &str) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({ "room_id": room_id, "session_id": sid, "text": text }),
    )
    .await
    .unwrap();
}

async fn pending_texts(state: &RoomsState, host: &FakeHost, room_id: &str, sid: &str) -> Vec<String> {
    let pending: Vec<crate::models::FeedEntry> = decode(
        owner_call(
            state,
            host,
            "owner_pending",
            json!({ "room_id": room_id, "session_id": sid }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    pending.into_iter().map(|e| e.post.text).collect()
}

#[tokio::test]
async fn acp_session_drains_mid_turn_once_and_wakes_tail_at_turn_end() {
    use crate::wake::SettleRequest;
    use dyna_room::types::{TurnCause, TurnOutcome};

    let (state, host, room_id, sid) = worker_host().await;
    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_1", 1)).await;
    send_dm(&state, &host, &room_id, &sid, "m1").await;

    let step0 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 0, Vec::new())).await.unwrap();
    assert!(step0.messages.iter().all(|m| !m.content.contains("m1")));
    let step1 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new())).await.unwrap();
    assert_eq!(step1.messages.iter().filter(|m| m.visible && m.content.contains("m1")).count(), 1);
    let step2 = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 2, Vec::new())).await.unwrap();
    assert!(step2.messages.is_empty());

    send_dm(&state, &host, &room_id, &sid, "m2").await;
    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(&state, &host, SettleRequest {
        room_id: room_id.clone(),
        session_id: sid.clone(),
        turn_id: "turn_1".into(),
        outcome: TurnOutcome::Completed,
        cause: TurnCause::None,
        final_text: "done 1".into(),
        error: String::new(),
    }).await.unwrap();
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == &sid));
    assert_eq!(pending_texts(&state, &host, &room_id, &sid).await, vec!["m2"]);
}

#[tokio::test]
async fn acp_session_rejects_stale_loop_turn_id_and_replays_steered_on_stop_or_disconnect() {
    use crate::wake::SettleRequest;
    use dyna_room::types::{TurnCause, TurnOutcome};

    let (state, host, room_id, sid) = worker_host().await;
    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_2", 2)).await;
    send_dm(&state, &host, &room_id, &sid, "m_stop").await;

    let stale = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 1, 1, Vec::new())).await.unwrap();
    assert!(stale.messages.iter().all(|m| !m.content.contains("m_stop")));
    let claimed = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 2, 1, Vec::new())).await.unwrap();
    assert!(claimed.messages.iter().any(|m| m.visible && m.content.contains("m_stop")));

    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(&state, &host, SettleRequest {
        room_id: room_id.clone(),
        session_id: sid.clone(),
        turn_id: "turn_2".into(),
        outcome: TurnOutcome::Stopped,
        cause: TurnCause::None,
        final_text: String::new(),
        error: String::new(),
    }).await.unwrap();
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == &sid));
    assert_eq!(pending_texts(&state, &host, &room_id, &sid).await, vec!["m_stop"]);

    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_3", 3)).await;
    let replayed = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 3, 1, Vec::new())).await.unwrap();
    assert!(replayed.messages.iter().any(|m| m.visible && m.content.contains("m_stop")));
    host.wakes.lock().unwrap().clear();
    wake::settle_active_turn(&state, &host, SettleRequest {
        room_id: room_id.clone(),
        session_id: sid.clone(),
        turn_id: "turn_3".into(),
        outcome: TurnOutcome::Failed,
        cause: TurnCause::None,
        final_text: String::new(),
        error: "acp_closed".into(),
    }).await.unwrap();
    assert!(host.wakes.lock().unwrap().iter().any(|(_, s)| s == &sid));
    assert_eq!(pending_texts(&state, &host, &room_id, &sid).await, vec!["m_stop"]);
}

#[tokio::test]
async fn acp_session_rejects_stale_hook_while_turn_b_is_active_with_turn_a_binding() {
    let (state, host, room_id, sid) = worker_host().await;
    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_a", 1)).await;
    set_active_turn(&state, &host, &room_id, &sid, "turn_b").await;
    send_dm(&state, &host, &room_id, &sid, "for_turn_b").await;

    let stale = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert!(stale.messages.is_empty());
    assert!(runtime(&state, &host, &room_id, &sid).await.last_context.is_empty());
    assert_eq!(pending_texts(&state, &host, &room_id, &sid).await, vec!["for_turn_b"]);
}

#[tokio::test]
async fn acp_session_leaves_direct_steer_queued_across_step_and_stop() {
    use crate::wake::SettleRequest;
    use dyna_room::types::{TurnCause, TurnOutcome};

    let (state, host, room_id, sid) = worker_host().await;
    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_1", 1)).await;
    owner_call(
        &state,
        &host,
        "steer_session",
        json!({ "room_id": &room_id, "session_id": &sid, "text": "direct pivot" }),
    )
    .await
    .unwrap();

    let step = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert!(step.messages.iter().all(|m| !m.content.contains("direct pivot")));
    assert_eq!(runtime(&state, &host, &room_id, &sid).await.queued_steers.len(), 1);

    wake::settle_active_turn(
        &state,
        &host,
        SettleRequest {
            room_id: room_id.clone(),
            session_id: sid.clone(),
            turn_id: "turn_1".into(),
            outcome: TurnOutcome::Stopped,
            cause: TurnCause::None,
            final_text: String::new(),
            error: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(runtime(&state, &host, &room_id, &sid).await.queued_steers.len(), 1);
}

#[tokio::test]
async fn acp_orphan_recovery_replays_steered_dm_without_replaying_turn_start() {
    let (state, host, room_id, sid) = worker_host().await;
    send_dm(&state, &host, &room_id, &sid, "turn_start_dm").await;
    {
        let mut rt = load_session(&state, &host, &room_id, &sid).await.unwrap();
        rt.value.open_deliveries[0].state = DeliveryState::Taken;
        rt.value.open_deliveries[0].turn = Some("turn_orphan".into());
        rt.value.open_deliveries[0].steered = false;
        rt.save(&host).await.unwrap();
    }
    seed_acp_turn(&state, &host, &room_id, &sid, ("turn_orphan", 4)).await;
    send_dm(&state, &host, &room_id, &sid, "mid_turn_dm").await;
    let step = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(sid.clone(), 4, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert!(step.messages.iter().any(|m| m.visible && m.content.contains("mid_turn_dm")));

    wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(pending_texts(&state, &host, &room_id, &sid).await, vec!["mid_turn_dm"]);
}
