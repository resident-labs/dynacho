use serde_json::{Value, json};

use super::{FakeHost, call, turn_input};

#[test]
fn clear_forwards_to_box_loop() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-clear", None)).expect("wake");
    host.http_calls.lock().unwrap().clear();
    host.box_http_replies.lock().unwrap().insert(
        "/service/service.loop/clear".to_owned(),
        (
            200,
            json!({ "session_id": "s-clear", "cleared": true }).to_string(),
        ),
    );

    let res = call(&host, "clear", json!({ "session_id": "s-clear" })).expect("clear");
    assert_eq!(res["session_id"], "s-clear");
    assert_eq!(res["cleared"], true);
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert!(
        calls[0]
            .url
            .ends_with("/sessions/s-clear/service/service.loop/clear")
    );
    assert_eq!(
        calls[0].body.as_deref(),
        Some(r#"{"session_id":"s-clear"}"#)
    );
}

#[test]
fn clear_without_box_returns_cleared_false() {
    let host = FakeHost::default();
    let res = call(&host, "clear", json!({ "session_id": "missing" })).expect("clear");
    assert_eq!(res["session_id"], "missing");
    assert_eq!(res["cleared"], false);
    assert!(host.http_calls.lock().unwrap().is_empty());
}

#[test]
fn write_file_forwards_to_box_fs_local() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-write", None)).expect("wake");
    host.http_calls.lock().unwrap().clear();

    let res = call(
        &host,
        "write_file",
        json!({
            "session_id": "s-write",
            "path": "/box/.dyna/transcripts/20261201T080000Z.md",
            "content": "# Transcript\nhello"
        }),
    )
    .expect("write_file");
    assert_eq!(res["ok"], true);
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .url
            .ends_with("/sessions/s-write/service/service.fs_local/write")
    );
    let body: Value = serde_json::from_str(calls[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["root"], "/");
    assert_eq!(body["path"], "box/.dyna/transcripts/20261201T080000Z.md");
    assert_eq!(body["content"], "# Transcript\nhello");
}

#[test]
fn write_file_validates_path_and_requires_box() {
    let host = FakeHost::default();
    let empty_err = call(
        &host,
        "write_file",
        json!({ "session_id": "s-1", "path": "   ", "content": "x" }),
    )
    .unwrap_err();
    assert_eq!(empty_err.code, "invalid_path");

    let dotdot_err = call(
        &host,
        "write_file",
        json!({ "session_id": "s-1", "path": "/box/../etc/passwd", "content": "x" }),
    )
    .unwrap_err();
    assert_eq!(dotdot_err.code, "invalid_path");

    let missing_err = call(
        &host,
        "write_file",
        json!({ "session_id": "s-none", "path": "/box/.dyna/t.md", "content": "x" }),
    )
    .unwrap_err();
    assert_eq!(missing_err.code, "not_found");
}
