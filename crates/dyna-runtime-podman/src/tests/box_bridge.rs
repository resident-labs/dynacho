use nacho_contracts::services;
use serde_json::{Value, json};

use super::{FakeHost, call, decode, ssh_host};
use crate::box_bridge::BoxEnsureRes;

const EXPECTED_AUTH: &str = "Bearer 0123456789abcdef0123456789abcdef0123456789abcdef";

fn set_reply(host: &FakeHost, suffix: &str, status: u16, body: &Value) {
    host.box_http_replies
        .lock()
        .unwrap()
        .insert(suffix.to_owned(), (status, body.to_string()));
}

#[test]
fn box_ensure_wakes_box_and_returns_ready_metadata() {
    let host = FakeHost::default();
    let res: BoxEnsureRes =
        decode(call(&host, "box_ensure", json!({ "session_id": "s-ensure" })).expect("ensure"))
            .unwrap();
    assert_eq!(
        res,
        BoxEnsureRes {
            session_id: "s-ensure".to_owned(),
            host_id: "local".to_owned(),
            ready: true,
        }
    );
    assert!(
        host.renewed
            .lock()
            .unwrap()
            .contains(&"podman:s-ensure".to_owned())
    );

    let remote = ssh_host("ovh-rise5", "dyna@ovh-rise5");
    let remote_res: BoxEnsureRes = decode(
        call(&remote, "box_ensure", json!({ "session_id": "s-remote" })).expect("remote ensure"),
    )
    .unwrap();
    assert_eq!(
        remote_res,
        BoxEnsureRes {
            session_id: "s-remote".to_owned(),
            host_id: "ovh-rise5".to_owned(),
            ready: true,
        }
    );
}

#[test]
fn box_ensure_rejects_empty_and_invalid_session_id() {
    let host = FakeHost::default();
    for bad in ["", "a/b", "a?b", "a#b", "a b", "a\nb", ".."] {
        let err = call(&host, "box_ensure", json!({ "session_id": bad })).expect_err("invalid");
        assert_eq!(err.code, "invalid_input");
    }
    assert!(host.http_calls.lock().unwrap().is_empty());
    assert!(host.exec_calls.lock().unwrap().is_empty());
    assert!(host.reservations.lock().unwrap().is_empty());
}

#[test]
fn box_call_service_forwards_list_defs_with_bearer_auth() {
    let host = FakeHost::default();
    let list_suffix = format!("/service/{}/list_defs", services::TOOLS);
    let list_reply = json!({
        "tools": [
            { "name": "read_file" },
            { "name": "job" }
        ]
    });
    set_reply(&host, &list_suffix, 200, &list_reply);

    let listed = call(
        &host,
        "box_call_service",
        json!({
            "session_id": "s-tools",
            "service": services::TOOLS,
            "method": "list_defs",
            "payload": Value::Null
        }),
    )
    .expect("list_defs");
    assert_eq!(listed, list_reply);

    let req = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .find(|req| req.url.ends_with(&list_suffix))
        .expect("list_defs request")
        .clone();
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.url,
        format!(
            "http://127.0.0.1:41234/sessions/s-tools/service/{}/list_defs",
            services::TOOLS
        )
    );
    assert_eq!(
        req.headers.get("authorization").map(String::as_str),
        Some(EXPECTED_AUTH)
    );
    assert_eq!(req.body.as_deref(), Some("null"));
}

#[test]
fn box_call_service_forwards_invoke_with_bearer_auth_and_renews_reservation() {
    let host = FakeHost::default();
    let invoke_suffix = format!("/service/{}/invoke", services::TOOLS);
    let invoke_reply = json!({
        "ok": true,
        "output": "hello from box",
        "nested": [1, 2]
    });
    set_reply(&host, &invoke_suffix, 200, &invoke_reply);

    let invoke_payload = json!({
        "name": "read_file",
        "arguments": { "path": "/box/a.txt" }
    });
    let invoked = call(
        &host,
        "box_call_service",
        json!({
            "session_id": "s-invoke",
            "service": services::TOOLS,
            "method": "invoke",
            "payload": invoke_payload
        }),
    )
    .expect("invoke");
    assert_eq!(invoked, invoke_reply);

    let req = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .find(|req| req.url.ends_with(&invoke_suffix))
        .expect("invoke request")
        .clone();
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.headers.get("authorization").map(String::as_str),
        Some(EXPECTED_AUTH)
    );
    let sent_body: Value = serde_json::from_str(req.body.as_deref().unwrap()).expect("json body");
    assert_eq!(sent_body, invoke_payload);
    assert_eq!(
        host.renewed
            .lock()
            .unwrap()
            .iter()
            .filter(|id| id.as_str() == "podman:s-invoke")
            .count(),
        2
    );
}

#[test]
fn box_call_service_rejects_invalid_segments_without_calling_http_or_podman() {
    let host = FakeHost::default();
    let bad_values = ["", "a/b", "a?b=1", "a#frag", "a b", "a\tb", "a\nb", ".", ".."];
    for bad in bad_values {
        let bad_service = call(
            &host,
            "box_call_service",
            json!({
                "session_id": "s-bad",
                "service": bad,
                "method": "invoke",
                "payload": {}
            }),
        )
        .expect_err("invalid service");
        assert_eq!(bad_service.code, "invalid_input");

        let bad_method = call(
            &host,
            "box_call_service",
            json!({
                "session_id": "s-bad",
                "service": services::TOOLS,
                "method": bad,
                "payload": {}
            }),
        )
        .expect_err("invalid method");
        assert_eq!(bad_method.code, "invalid_input");

        let bad_session = call(
            &host,
            "box_call_service",
            json!({
                "session_id": bad,
                "service": services::TOOLS,
                "method": "invoke",
                "payload": {}
            }),
        )
        .expect_err("invalid session");
        assert_eq!(bad_session.code, "invalid_input");
    }
    assert!(host.http_calls.lock().unwrap().is_empty());
    assert!(host.exec_calls.lock().unwrap().is_empty());
    assert!(host.reservations.lock().unwrap().is_empty());
}

#[test]
fn box_call_service_surfaces_http_errors_from_the_box() {
    let host = FakeHost::default();
    let invoke_suffix = format!("/service/{}/invoke", services::TOOLS);
    set_reply(
        &host,
        &invoke_suffix,
        500,
        &json!({ "error": "tool crashed" }),
    );
    let err = call(
        &host,
        "box_call_service",
        json!({
            "session_id": "s-err",
            "service": services::TOOLS,
            "method": "invoke",
            "payload": {}
        }),
    )
    .expect_err("http 500");
    assert_eq!(err.code, "podman_http");
    assert!(err.message.contains("500"));
    assert!(err.message.contains("tool crashed"));

    set_reply(&host, &invoke_suffix, 404, &json!({ "error": "missing" }));
    let missing = call(
        &host,
        "box_call_service",
        json!({
            "session_id": "s-err",
            "service": services::TOOLS,
            "method": "invoke",
            "payload": {}
        }),
    )
    .expect_err("http 404");
    assert_eq!(missing.code, "podman_http");
    assert!(missing.message.contains("404"));
}
