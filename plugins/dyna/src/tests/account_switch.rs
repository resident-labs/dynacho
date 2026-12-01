use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::services;
use nacho_contracts::session::SessionEvent;
use serde_json::json;

use super::*;
use crate::account_switch;
use crate::manifest::PODMAN_SERVICE;
use crate::wake::SettleRequest;

async fn setup_active_switch_turn(
    state: &RoomsState,
    host: &FakeHost,
    text: &str,
    vendor: &str,
) -> (String, String) {
    let created = setup_room(state, host).await;
    let room_id = created.room.id;
    let root_id = created.root_session.id;
    let post = json!({"room_id": &room_id, "text": text});
    owner_call(state, host, "owner_post", post).await.unwrap();
    claim_pending_as_orphan(state, host, &room_id, &root_id, "t1").await;
    account_switch::on_account_switch(
        host,
        json!({"session_id": &root_id, "provider_id": vendor, "from_account_id": "acc-a"}),
    )
    .await
    .unwrap();
    (room_id, root_id)
}

async fn settle_failed_switch(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
) {
    wake::settle_active_turn(
        state,
        host,
        SettleRequest {
            room_id: room_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: "t1".to_owned(),
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: "account_switch".to_owned(),
        },
    )
    .await
    .unwrap();
}

#[test]
fn transcript_keeps_full_text_and_args_and_truncates_large_tool_results() {
    let long_output = format!("{}é{}", "a".repeat(2047), "z".repeat(500));
    let events = vec![
        SessionEvent {
            seq: 1,
            session_id: "s1".to_owned(),
            kind: "user_message".to_owned(),
            payload: json!({ "role": "user", "content": "please inspect main.rs" }),
        },
        SessionEvent {
            seq: 2,
            session_id: "s1".to_owned(),
            kind: "assistant_message".to_owned(),
            payload: json!({ "role": "assistant", "content": "Checking main.rs now." }),
        },
        SessionEvent {
            seq: 3,
            session_id: "s1".to_owned(),
            kind: "tool_call".to_owned(),
            payload: json!({
                "call_id": "c1",
                "name": "read_file",
                "arguments": { "path": "src/main.rs", "start_line": 1 }
            }),
        },
        SessionEvent {
            seq: 4,
            session_id: "s1".to_owned(),
            kind: "tool_result".to_owned(),
            payload: json!({ "call_id": "c1", "ok": true, "result": long_output }),
        },
    ];

    let md = account_switch::render_transcript(&events);
    assert!(md.contains("please inspect main.rs"));
    assert!(md.contains("Checking main.rs now."));
    assert!(md.contains("read_file"));
    assert!(md.contains("src/main.rs"));
    assert!(md.contains("[truncated at 2 KB"));
    assert!(!md.contains(&"z".repeat(100)));
}

#[tokio::test]
async fn failed_turn_with_switch_and_queued_dm_starts_one_handoff_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    *host.podman_boxed.lock().unwrap() = true;
    let (room_id, root_id) =
        setup_active_switch_turn(&state, &host, "initial task", "claude").await;
    host.session_events.lock().unwrap().push(json!({
        "seq": 1, "session_id": &root_id, "kind": "user_message",
        "payload": { "role": "user", "content": "initial task" }
    }));
    let dm = json!({"room_id": &room_id, "session_id": &root_id, "text": "urgent follow-up DM"});
    owner_call(&state, &host, "owner_dm", dm).await.unwrap();
    host.wakes.lock().unwrap().clear();
    let feed_before = store::read_feed(&host, &room_id, 0, None)
        .await
        .unwrap()
        .len();

    settle_failed_switch(&state, &host, &room_id, &root_id).await;

    assert!(!account_switch::has_fresh(&host, &root_id).await.unwrap());
    let feed_after = store::read_feed(&host, &room_id, 0, None)
        .await
        .unwrap()
        .len();
    assert_eq!(feed_after, feed_before);
    let writes = host.podman_writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 1);
    let path = writes[0]["path"].as_str().unwrap().to_owned();
    assert!(path.starts_with("/box/.dyna/transcripts/"));
    assert!(
        writes[0]["content"]
            .as_str()
            .unwrap()
            .contains("initial task")
    );
    assert_eq!(host.clears.lock().unwrap()[0].0, PODMAN_SERVICE);
    assert_eq!(
        host.wakes.lock().unwrap().clone(),
        vec![(room_id.clone(), root_id.clone())]
    );

    host.turn_results
        .lock()
        .unwrap()
        .push_back(Ok(completed_turn(&root_id)));
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    let reqs = host.turn_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0]
            .prompt
            .contains("Your account changed, so this is a new conversation")
    );
    assert!(reqs[0].prompt.contains(&path));
    assert!(reqs[0].prompt.contains("urgent follow-up DM"));
}

fn completed_turn(session_id: &str) -> TurnRes {
    TurnRes {
        session_id: session_id.to_owned(),
        turn_id: 2,
        step: 1,
        phase: LoopPhase::Completed {
            answer: "resumed".to_owned(),
        },
        steps_executed: 1,
    }
}

#[tokio::test]
async fn host_session_switch_falls_back_to_local_fs_and_loop_clear() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, root_id) = setup_active_switch_turn(&state, &host, "host task", "codex").await;
    host.wakes.lock().unwrap().clear();

    settle_failed_switch(&state, &host, &room_id, &root_id).await;

    let local_writes = host.local_writes.lock().unwrap().clone();
    assert_eq!(local_writes.len(), 1);
    assert!(
        local_writes[0]["path"]
            .as_str()
            .unwrap()
            .starts_with(".dyna/transcripts/")
    );
    let clears = host.clears.lock().unwrap().clone();
    assert_eq!(clears.len(), 1);
    assert_eq!(clears[0].0, services::LOOP);
}
