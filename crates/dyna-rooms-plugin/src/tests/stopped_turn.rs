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
async fn a_failed_log_read_still_delivers_the_answer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, lead) = lead_with_brief(&state, &host).await;
    queue_turn(&host, &lead, 1, "answer anyway");
    log_cancelled(&host, 1, &lead, 1);
    *host.get_events_fails.lock().unwrap() = true;
    wake::wake_session(&state, &host, &room_id, &lead)
        .await
        .unwrap();
    assert_eq!(
        replies_from(&host, &room_id, &lead).await,
        vec!["answer anyway"]
    );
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
