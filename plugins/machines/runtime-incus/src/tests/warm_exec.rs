use super::*;

async fn setup_warm_instance(host: &FakeHost, gate: &Gate, sid: &str) -> String {
    let name = setup_running_instance(host, gate, sid).await;
    let _ = dispatch_ok(
        host,
        gate,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": sid }),
    )
    .await;
    name
}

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
                    "return": 0,
                    "output": {
                        "1": format!("/1.0/instances/{name}/logs/warm.stdout"),
                        "2": format!("/1.0/instances/{name}/logs/warm.stderr")
                    }
                }
            }
        }),
    );
    host.set_http_text("GET", "warm.stdout", 200, stdout);
    host.set_http_text("GET", "warm.stderr", 200, "");
}

#[tokio::test]
async fn warm_run_command_skips_instance_get() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-skip";
    let name = setup_warm_instance(&host, &gate, sid).await;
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
    let instance_gets = calls
        .iter()
        .filter(|c| c.method == "GET" && c.url.ends_with(&format!("/1.0/instances/{name}")))
        .count();
    assert_eq!(instance_gets, 0);
}

#[tokio::test]
async fn warm_run_command_recovers_on_pre_exec_not_running() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-warm-recover";
    let name = setup_warm_instance(&host, &gate, sid).await;
    host.set_http_json(
        "GET",
        &format!("/1.0/instances/{name}"),
        200,
        json!({ "type": "sync", "metadata": { "name": name, "status": "Stopped", "type": "container" } }),
    );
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
        json!({ "type": "sync", "metadata": { "id": "op-start", "err": "" } }),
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
    assert!(
        calls
            .iter()
            .any(|c| c.method == "PUT" && c.url.contains("/state"))
    );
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
        let name = setup_warm_instance(&host, &gate, sid).await;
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
    let name = setup_warm_instance(&host, &gate, sid).await;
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
