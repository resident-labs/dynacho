use serde_json::{Value, json};

use super::{FakeHost, call, turn_input};

#[test]
fn cancel_turn_posts_to_the_box_loop() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-cancel", None)).expect("wake");
    host.http_calls.lock().unwrap().clear();
    let res = call(&host, "cancel_turn", json!({ "session_id": "s-cancel" })).expect("cancel");
    assert_eq!(res, Value::Null);
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert!(
        calls[0]
            .url
            .ends_with("/sessions/s-cancel/service/service.loop/cancel_turn")
    );
    assert_eq!(
        calls[0].body.as_deref(),
        Some(r#"{"session_id":"s-cancel"}"#)
    );
}

#[test]
fn cancel_turn_without_a_box_is_a_no_op() {
    let host = FakeHost::default();
    let res = call(&host, "cancel_turn", json!({ "session_id": "none" })).expect("cancel");
    assert_eq!(res, Value::Null);
    assert!(host.http_calls.lock().unwrap().is_empty());
}

#[test]
fn cancel_turn_ignores_an_unreachable_box_but_reports_http_errors() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-down", None)).expect("wake");
    *host.box_unreachable.lock().unwrap() = true;
    let res = call(&host, "cancel_turn", json!({ "session_id": "s-down" })).expect("cancel");
    assert_eq!(res, Value::Null);
    *host.box_unreachable.lock().unwrap() = false;
    *host.cancel_status.lock().unwrap() = Some(500);
    let err = call(&host, "cancel_turn", json!({ "session_id": "s-down" })).unwrap_err();
    assert_eq!(err.code, "podman_http");
}
