use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;

async fn lead_with_brief(state: &RoomsState, host: &FakeHost) -> (String, String) {
    let created = setup_room(state, host).await;
    let room_id = created.room.id.clone();
    let lead: StartSessionRes = decode(
        owner_call(
            state,
            host,
            "owner_start_session",
            json!({"room_id": &room_id, "name": "lead", "parent": &created.root_session.id, "profile": "test", "brief": "ship feature"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    (room_id, lead.session.id)
}

fn queue_turn(host: &FakeHost, session_id: &str, loop_turn_id: u64, answer: &str) {
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: session_id.to_owned(),
            turn_id: loop_turn_id,
            step: 1,
            phase: LoopPhase::Completed {
                answer: answer.to_owned(),
            },
            steps_executed: 1,
        }));
}

fn log_cancelled(host: &FakeHost, seq: u64, session_id: &str, loop_turn_id: u64) {
    host.session_events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(json!({
            "seq": seq,
            "session_id": session_id,
            "kind": "cancelled",
            "payload": { "session_id": session_id, "turn_id": loop_turn_id, "answer": "Stopped." }
        }));
}

async fn replies_from(host: &FakeHost, room_id: &str, session_id: &str) -> Vec<String> {
    let from = Principal::session(session_id);
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.from == from)
        .map(|e| e.post.text)
        .collect()
}

#[tokio::test]
async fn a_cancelled_event_for_the_turn_settles_it_stopped_with_no_reply() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "Stopped.");
    log_cancelled(&host, 1, &lead, 1);
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.last_log_seq, 1);
}

#[tokio::test]
async fn a_completed_turn_delivers_its_answer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "all done");
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert_eq!(replies_from(&host, &room_id, &lead).await, vec!["all done"]);
}

#[tokio::test]
async fn an_answer_reading_stopped_without_a_cancelled_event_is_delivered() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "Stopped.");
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert_eq!(replies_from(&host, &room_id, &lead).await, vec!["Stopped."]);
}

#[tokio::test]
async fn a_cancelled_event_for_another_turn_is_not_this_turns_stop() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "first answer");
    log_cancelled(&host, 5, &lead, 2);
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert_eq!(
        replies_from(&host, &room_id, &lead).await,
        vec!["first answer"]
    );
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.last_log_seq, 5);

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": &room_id, "text": "again", "mentions": ["@lead"]}),
    )
    .await
    .unwrap();
    queue_turn(&host, &lead, 2, "second answer");
    log_cancelled(&host, 6, &lead, 2);
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert_eq!(
        replies_from(&host, &room_id, &lead).await,
        vec!["first answer"]
    );
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.last_log_seq, 6);
}

#[tokio::test]
async fn a_failed_log_read_defers_settlement_until_the_cancelled_event_is_readable() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    crate::handoff_boundary::ensure(&host, &lead).await.unwrap();
    queue_turn(&host, &lead, 1, "do not send this answer");
    log_cancelled(&host, 1, &lead, 1);
    *host.get_events_fails.lock().unwrap() = true;
    let error = wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap_err();
    assert_eq!(error.code, "unavailable");
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    let active = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value
        .active_turn
        .unwrap();
    super::terminal_recovery::terminal_checkpoint(
        &host,
        &lead,
        &active.turn_id,
        1,
        "do not send this answer",
    )
    .await;
    *host.get_events_fails.lock().unwrap() = false;
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.last_log_seq, 1);
    assert_eq!(host.turn_reqs.lock().unwrap().len(), 1);
    assert!(host.resume_reqs.lock().unwrap().is_empty());
}

fn log_messages(host: &FakeHost, session_id: &str, count: u64) {
    let mut log = host
        .session_events
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for seq in 1..=count {
        let kind = if seq % 2 == 0 {
            "assistant_message"
        } else {
            "user_message"
        };
        log.push(json!({
            "seq": seq,
            "session_id": session_id,
            "kind": kind,
            "payload": { "content": "text" }
        }));
    }
}

async fn stopped_after(messages: u64) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "Stopped.");
    log_messages(&host, &lead, messages);
    log_cancelled(&host, messages + 1, &lead, 1);
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.last_log_seq, messages + 1);
}

#[tokio::test]
async fn a_cancelled_event_after_more_than_one_page_of_log_still_stops_the_turn() {
    stopped_after(1100).await;
}

#[tokio::test]
async fn a_cancelled_event_closing_exactly_one_full_page_still_stops_the_turn() {
    stopped_after(499).await;
}

async fn close_session(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str) {
    let _ = owner_call(
        state,
        host,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": session_id }),
    )
    .await
    .unwrap();
}

fn recorded_cancels(host: &FakeHost) -> Vec<(String, Value)> {
    host.cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn take_wakes(host: &FakeHost) -> Vec<(String, String)> {
    std::mem::take(&mut *host.wakes.lock().unwrap_or_else(|e| e.into_inner()))
}

async fn posts_from(host: &FakeHost, room_id: &str, session_id: &str) -> usize {
    let from = Principal::session(session_id);
    store::read_feed(host, room_id, 0, None)
        .await
        .unwrap()
        .iter()
        .filter(|e| e.from == from)
        .count()
}

#[tokio::test]
async fn a_closed_session_cannot_post_and_wakes_nobody() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    close_session(&state, &host, &room_id, &lead).await;
    take_wakes(&host);

    let refused = tool_call(&state, &host, &lead, "post", json!({"text": "still here"})).await;

    assert!(!refused.ok);
    assert!(
        refused.summary.contains("session_closed"),
        "{}",
        refused.summary
    );
    assert_eq!(posts_from(&host, &room_id, &lead).await, 0);
    assert!(take_wakes(&host).is_empty());
}

#[tokio::test]
async fn closing_a_session_cancels_its_turn_on_the_runtime() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.runtimes_cancel.lock().unwrap_or_else(|e| e.into_inner()) = true;
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    set_active_turn(&state, &host, &room_id, &lead, "turn_live").await;

    close_session(&state, &host, &room_id, &lead).await;

    let cancels = recorded_cancels(&host);
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].0, services::RUNTIMES);
    assert_eq!(cancels[0].1["session_id"], lead.as_str());
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert!(rt.active_turn.is_none());

    queue_turn(&host, &lead, 1, "late answer");
    take_wakes(&host);
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(take_wakes(&host).iter().all(|(_, sid)| sid != &lead));
}

#[tokio::test]
async fn closing_a_session_asks_the_loop_when_there_is_no_runtime_registry() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    set_active_turn(&state, &host, &room_id, &lead, "turn_live").await;

    close_session(&state, &host, &room_id, &lead).await;

    let cancels = recorded_cancels(&host);
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].0, services::LOOP);
    assert_eq!(cancels[0].1["session_id"], lead.as_str());
}

#[tokio::test]
async fn closing_a_session_cancels_an_active_descendant_turn_too() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.runtimes_cancel.lock().unwrap_or_else(|e| e.into_inner()) = true;
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, &room_id, "worker", &lead.session.id).await;
    set_active_turn(&state, &host, &room_id, &lead.session.id, "turn_lead").await;
    set_active_turn(&state, &host, &room_id, &worker.session.id, "turn_worker").await;

    close_session(&state, &host, &room_id, &lead.session.id).await;

    let mut cancelled: Vec<String> = recorded_cancels(&host)
        .into_iter()
        .map(|(_, input)| input["session_id"].as_str().unwrap_or_default().to_owned())
        .collect();
    cancelled.sort();
    let mut expected = vec![lead.session.id.clone(), worker.session.id.clone()];
    expected.sort();
    assert_eq!(cancelled, expected);
}

#[tokio::test]
async fn a_live_session_still_posts() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;

    let posted = tool_call(&state, &host, &lead, "post", json!({"text": "hello room"})).await;

    assert!(posted.ok, "{}", posted.output);
    assert_eq!(
        replies_from(&host, &room_id, &lead).await,
        vec!["hello room"]
    );
}

#[tokio::test]
async fn pausing_a_session_still_holds_its_turn_without_cancelling_it() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    let paused: SetSessionPausedRes = decode(
        owner_call(
            &state,
            &host,
            "set_session_paused",
            json!({ "room_id": &room_id, "session_id": &lead, "paused": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(paused.paused);
    take_wakes(&host);

    owner_call(
        &state,
        &host,
        "owner_post",
        json!({ "room_id": &room_id, "text": "next up", "mentions": ["@lead"] }),
    )
    .await
    .unwrap();
    assert!(take_wakes(&host).iter().all(|(_, sid)| sid != &lead));
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();

    assert!(host.turn_reqs.lock().unwrap().is_empty());
    assert!(recorded_cancels(&host).is_empty());
    assert!(replies_from(&host, &room_id, &lead).await.is_empty());
    let rt = load_session(&state, &host, &room_id, &lead)
        .await
        .unwrap()
        .value;
    assert_eq!(rt.open_deliveries.len(), 2);
    assert_eq!(
        rt.open_deliveries.last().unwrap().state,
        DeliveryState::Pending
    );
}
