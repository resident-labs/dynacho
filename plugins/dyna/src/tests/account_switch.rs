use dyna_accounts_contracts::{AccountProvider, AuthKind};
use dyna_room::types::{TurnCause, TurnOutcome};
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::services;
use nacho_contracts::session::SessionEvent;
use serde_json::json;

use super::*;
use crate::account_switch;
use crate::wake::SettleRequest;

const CLI_HISTORY: &str = "service.mock.cli.history";

async fn setup_active_switch_turn(
    state: &RoomsState,
    host: &FakeHost,
    text: &str,
    vendor: &str,
) -> (String, String) {
    let cli = vendor == "claude-code";
    host.account_providers
        .lock()
        .unwrap()
        .push(AccountProvider {
            id: vendor.to_owned(),
            name: vendor.to_owned(),
            icon: String::new(),
            service: if cli {
                CLI_HISTORY
            } else {
                "service.mock.model_pool"
            }
            .to_owned(),
            runtime_id: cli.then(|| "agent-cli".to_owned()),
            auth_kind: AuthKind::SignIn,
            capabilities: Vec::new(),
        });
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

async fn settle_failed_turn(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    turn_id: &str,
) {
    wake::settle_active_turn(
        state,
        host,
        SettleRequest {
            room_id: room_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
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
    let (room_id, root_id) =
        setup_active_switch_turn(&state, &host, "initial task", "claude-code").await;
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

    settle_failed_turn(&state, &host, &room_id, &root_id, "t1").await;

    assert!(!host.kv.lock().unwrap().contains_key(&(
        store::NS_SESS.to_owned(),
        account_switch::fresh_key(&root_id),
    )));
    let feed_after = store::read_feed(&host, &room_id, 0, None)
        .await
        .unwrap()
        .len();
    assert_eq!(feed_after, feed_before);
    let writes = host.local_writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 1);
    let path = writes[0]["path"].as_str().unwrap().to_owned();
    assert!(path.starts_with(".dyna/transcripts/"));
    assert!(
        writes[0]["content"]
            .as_str()
            .unwrap()
            .contains("initial task")
    );
    assert_eq!(
        *host.clears.lock().unwrap(),
        [
            (services::LOOP.to_owned(), json!({"session_id": root_id})),
            (
                CLI_HISTORY.to_owned(),
                json!({"session_id": root_id, "provider_id":"claude-code", "account_id":"acc-a"})
            ),
        ],
    );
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
    assert_eq!(
        reqs[0]
            .prompt
            .matches("Your account changed, so this is a new conversation")
            .count(),
        1
    );
    assert_ne!(reqs[0].model_config.provider, "claude-code");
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

    settle_failed_turn(&state, &host, &room_id, &root_id, "t1").await;

    let local_writes = host.local_writes.lock().unwrap().clone();
    assert_eq!(local_writes.len(), 1);
    assert_eq!(local_writes[0]["root"], ".");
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

#[tokio::test]
async fn reset_or_loop_clear_failure_settles_without_handoff() {
    for service in [services::LOOP, CLI_HISTORY] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let (room_id, root_id) =
            setup_active_switch_turn(&state, &host, "task", "claude-code").await;
        let dm = json!({"room_id": &room_id, "session_id": &root_id, "text": "follow-up while switching"});
        owner_call(&state, &host, "owner_dm", dm).await.unwrap();
        *host.clear_failure.lock().unwrap() = Some(service.to_owned());
        host.wakes.lock().unwrap().clear();

        settle_failed_turn(&state, &host, &room_id, &root_id, "t1").await;

        assert!(host.wakes.lock().unwrap().is_empty());
        assert!(host.turn_reqs.lock().unwrap().is_empty());
        assert_eq!(
            host.clears.lock().unwrap().len(),
            if service == services::LOOP { 1 } else { 2 }
        );
        let rt = load_session(&state, &host, &room_id, &root_id)
            .await
            .unwrap();
        assert!(rt.value.active_turn.is_none());
        assert!(rt.value.queued_steers.is_empty());
        assert!(crate::waiting::has_pending_wake(&rt.value));
        assert!(host.events.lock().unwrap().iter().any(|(topic, event)| {
            topic == TOPIC_SESSION_TURN_SETTLED
                && event["outcome"] == "failed"
                && event["error"] == "Could not switch accounts: could not clear conversation"
        }));
        assert!(!host.kv.lock().unwrap().contains_key(&(
            store::NS_SESS.to_owned(),
            account_switch::fresh_key(&root_id),
        )));
    }
}

#[tokio::test]
async fn transcript_read_or_project_lookup_failure_prevents_reset() {
    for (events_fail, error) in [
        (true, "get_events failed"),
        (false, "project lookup failed"),
    ] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let (room_id, root_id) =
            setup_active_switch_turn(&state, &host, "task", "claude-code").await;
        *host.get_events_fails.lock().unwrap() = events_fail;
        *host.project_lookup_fails.lock().unwrap() = !events_fail;
        host.wakes.lock().unwrap().clear();

        settle_failed_turn(&state, &host, &room_id, &root_id, "t1").await;

        assert!(host.wakes.lock().unwrap().is_empty());
        assert!(host.clears.lock().unwrap().is_empty());
        assert!(host.local_writes.lock().unwrap().is_empty());
        assert!(host.events.lock().unwrap().iter().any(|(topic, event)| {
            topic == TOPIC_SESSION_TURN_SETTLED
                && event["error"] == format!("Could not switch accounts: {error}")
        }));
    }
}

#[tokio::test]
async fn marker_cleanup_failure_after_save_reports_an_error_without_another_settlement() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, root_id) = setup_active_switch_turn(&state, &host, "task", "claude-code").await;
    *host.fail_delete_key.lock().unwrap() = Some(account_switch::fresh_key(&root_id));
    host.wakes.lock().unwrap().clear();
    let feed_before = store::read_feed(&host, &room_id, 0, None)
        .await
        .unwrap()
        .len();

    settle_failed_turn(&state, &host, &room_id, &root_id, "t1").await;

    assert!(host.wakes.lock().unwrap().is_empty());
    assert_eq!(host.clears.lock().unwrap().len(), 2);
    let rt = load_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(rt.value.active_turn.is_none());
    assert_eq!(rt.value.queued_steers.len(), 1);
    assert_eq!(
        store::read_feed(&host, &room_id, 0, None)
            .await
            .unwrap()
            .len(),
        feed_before
    );
    let events = host.session_events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "error");
    assert_eq!(
        events[0]["payload"]["content"],
        "Conversation reset, but could not finish the account switch: marker delete failed"
    );
}
