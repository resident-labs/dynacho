use nacho_contracts::agent::PreModelPayload;
use serde_json::{Value, json};

use super::*;

fn answer(content: &str) -> Reply {
    Reply::Status(
        200,
        json!({ "ok": true, "result": {"session_id": "s1", "turn_id": 1, "step": 1, "messages": [{"content": content}]} }),
    )
}

fn pre_model_at(host: &FakeHost, turn_id: u64, step: u32) -> PreModelPayload {
    block_on(api::on_pre_model(
        host,
        &config(),
        PreModelPayload {
            session_id: "s1".to_owned(),
            turn_id,
            step,
            messages: Vec::new(),
        },
    ))
}

fn stored(host: &FakeHost) -> Option<Value> {
    let kv = host.kv.lock().unwrap_or_else(|err| err.into_inner());
    kv.values().next().cloned()
}

fn contents(payload: &PreModelPayload) -> Vec<&str> {
    payload.messages.iter().map(|m| m.content.as_str()).collect()
}

#[test]
fn a_failed_call_is_retried_once_for_the_same_step() {
    let host = FakeHost::answering(vec![Reply::Fail("link_unreachable"), answer("steer")]);
    let updated = pre_model_at(&host, 1, 1);
    assert_eq!(contents(&updated), ["steer"]);
    let sent = host.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
}

#[test]
fn a_call_that_fails_twice_keeps_the_payload_and_stops_retrying() {
    let host = FakeHost::answering(vec![
        Reply::Fail("link_unreachable"),
        Reply::Fail("link_unreachable"),
        answer("never"),
    ]);
    let updated = pre_model_at(&host, 1, 1);
    assert!(updated.messages.is_empty());
    assert_eq!(host.sent().len(), 2);
}

#[test]
fn the_first_call_names_no_applied_step() {
    let host = FakeHost::answering(vec![answer("a")]);
    pre_model_at(&host, 1, 1);
    assert_eq!(host.sent()[0]["applied"], Value::Null);
}

#[test]
fn applied_moves_only_after_a_successful_call_and_the_next_call_carries_it() {
    let host = FakeHost::answering(vec![
        answer("a"),
        Reply::Fail("link_unreachable"),
        Reply::Fail("link_unreachable"),
        answer("c"),
    ]);
    pre_model_at(&host, 1, 1);
    assert_eq!(stored(&host), Some(json!({"turn_id": 1, "step": 1})));
    pre_model_at(&host, 1, 2);
    assert_eq!(stored(&host), Some(json!({"turn_id": 1, "step": 1})));
    pre_model_at(&host, 1, 3);
    let sent = host.sent();
    assert_eq!(sent[1]["applied"], json!({"turn_id": 1, "step": 1}));
    assert_eq!(sent[2]["applied"], json!({"turn_id": 1, "step": 1}));
    assert_eq!(sent[3]["applied"], json!({"turn_id": 1, "step": 1}));
    assert_eq!(stored(&host), Some(json!({"turn_id": 1, "step": 3})));
}

#[test]
fn a_restarted_client_names_the_step_it_stored() {
    let host = FakeHost::answering(vec![answer("a")]);
    pre_model_at(&host, 2, 5);
    let restarted = FakeHost::answering(vec![answer("b")]);
    *restarted.kv.lock().unwrap_or_else(|err| err.into_inner()) =
        host.kv.lock().unwrap_or_else(|err| err.into_inner()).clone();
    pre_model_at(&restarted, 3, 1);
    assert_eq!(restarted.sent()[0]["applied"], json!({"turn_id": 2, "step": 5}));
}
