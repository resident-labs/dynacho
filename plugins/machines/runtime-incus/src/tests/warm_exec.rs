use std::future::Future;
use std::task::{Context, Waker};

use super::*;

fn mock_ok_exec(host: &FakeHost, name: &str, stdout: &str) {
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-warm" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-warm/wait",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "id": "op-warm",
                "err": "",
                "metadata": {
                    "return": 0
                }
            }
        }),
    );
    host.mock_capture(0, stdout);
}

#[tokio::test]
async fn warm_run_command_skips_instance_get() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-skip";
    let name = setup_running_instance(&host, &gate, sid).await;
    mock_ok_exec(&host, &name, "fast\n");
    host.http_calls.lock().unwrap().clear();

    let res: InvokeToolRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": sid,
                "tool_name": "run_command",
                "arguments": { "command": "echo fast" }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(res.ok);
    assert_eq!(res.output, "fast\n");

    let calls = host.http_calls.lock().unwrap();
    let [exec, wait, files] = calls.as_slice() else {
        panic!("expected exactly POST exec, GET wait and GET files");
    };
    assert_eq!(exec.method, "POST");
    assert!(exec.url.ends_with("/exec"));
    assert_eq!(wait.method, "GET");
    assert!(wait.url.contains("/op-warm/wait?"));
    assert_eq!(files.method, "GET");
    assert!(files.url.contains(CAPTURE_URL));
    assert_eq!(files.headers["range"], crate::exec_output::Capture::range());
}

#[tokio::test]
async fn warm_run_command_dispatches_while_lifecycle_gate_is_held() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-while-cold";
    let name = setup_running_instance(&host, &gate, sid).await;
    mock_ok_exec(&host, &name, "warm\n");
    let lifecycle = gate.hold().await;
    let mut invocation = std::pin::pin!(dispatch_ok(
        &host,
        &gate,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": sid, "tool_name": "run_command", "arguments": { "command": "echo warm" } }),
    ));

    assert!(
        invocation
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    {
        let calls = host.http_calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].method, "POST");
        assert!(calls[0].url.ends_with("/exec"));
    }
    drop(lifecycle);
    let result: InvokeToolRes = decode(invocation.await).unwrap();
    assert_eq!(result.output, "warm\n");
}

#[tokio::test]
async fn warm_run_command_recovers_on_pre_exec_not_running() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-recover";
    let name = setup_running_instance(&host, &gate, sid).await;
    host.mock_incus_instance(&name, "Stopped");
    host.set_http_json(
        "PUT",
        &format!("/1.0/instances/{name}/state"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-start" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-start/wait",
        200,
        json!({ "type": "sync", "metadata": { "id": "op-start", "status_code": 200, "err": "" } }),
    );
    mock_ok_exec(&host, &name, "recovered\n");
    host.push_http_once(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        400,
        r#"{"type":"error","error":"Instance is not running","error_code":400}"#,
    );
    host.http_calls.lock().unwrap().clear();

    let res: InvokeToolRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": sid,
                "tool_name": "run_command",
                "arguments": { "command": "echo recovered" }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(res.ok);
    assert_eq!(res.output, "recovered\n");

    let calls = host.http_calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.method == "POST" && c.url.contains("/exec"))
            .count(),
        2
    );
    assert!(calls.iter().any(|c| c.method == "PUT" && c.url.contains("/state")));
}

#[tokio::test]
async fn warm_exec_reports_definite_refusals_without_claiming_dispatch() {
    for (status, message, recovery_fails, expected_posts) in [
        (400, "Instance is not running", true, 1),
        (404, "Instance not found", false, 2),
    ] {
        let host = FakeHost::default();
        let gate = Gate::default();
        let sid = "ses-warm-refused";
        let name = setup_running_instance(&host, &gate, sid).await;
        host.set_http_json(
            "POST",
            &format!("/1.0/instances/{name}/exec"),
            status,
            json!({ "type": "error", "error": message, "error_code": status }),
        );
        if recovery_fails {
            host.set_http_text("GET", &format!("/1.0/instances/{name}"), 500, "unavailable");
        }
        host.http_calls.lock().unwrap().clear();
        let err = api::dispatch(
            &host,
            &gate,
            SERVICE,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": sid,
                "tool_name": "run_command",
                "arguments": { "command": "echo refused" }
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "sandbox_exec_not_dispatched");
        let calls = host.http_calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| c.method == "POST").count(),
            expected_posts
        );
        assert!(!calls.iter().any(|c| c.url.contains("/operations/")));
    }
}

#[tokio::test]
async fn warm_run_command_does_not_retry_unrecognized_post_errors() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-no-retry";
    let name = setup_running_instance(&host, &gate, sid).await;
    for status in [404, 500] {
        host.set_http_text(
            "POST",
            &format!("/1.0/instances/{name}/exec"),
            status,
            "unexpected upstream response",
        );
        host.http_calls.lock().unwrap().clear();

        let err = api::dispatch(
            &host,
            &gate,
            SERVICE,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": sid,
                "tool_name": "run_command",
                "arguments": { "command": "echo fail" }
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "incus_http");

        let calls = host.http_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert!(calls[0].url.contains("/exec"));
    }
}
