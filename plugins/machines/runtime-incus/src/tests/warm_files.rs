use super::*;

const FILE_PATH: &str = "/files?path=/workspace/test.txt";

#[tokio::test]
async fn warm_file_recovers_once_on_explicit_missing_instance() {
    for (tool, method) in [("read_file", "GET"), ("write_file", "POST")] {
        let host = FakeHost::default();
        let gate = Gate::default();
        let sid = "ses-missing-instance";
        let name = setup_warm_instance(&host, &gate, sid).await;
        host.set_http_text(method, FILE_PATH, 200, "ready");
        host.push_http_once(
            method,
            FILE_PATH,
            404,
            r#"{"type":"error","error":"Instance not found","error_code":404}"#,
        );
        host.http_calls.lock().unwrap().clear();

        let res: InvokeToolRes = decode(
            dispatch_ok(
                &host,
                &gate,
                METHOD_SANDBOX_INVOKE_TOOL,
                json!({
                    "session_id": sid,
                    "tool_name": tool,
                    "arguments": { "path": "test.txt", "content": "ready" }
                }),
            )
            .await,
        )
        .unwrap();
        assert!(res.ok);
        let calls = host.http_calls.lock().unwrap();
        let [attempt, ensure, retry] = calls.as_slice() else {
            panic!("expected one readiness check and one retry");
        };
        assert_eq!(attempt.method, method);
        assert!(attempt.url.ends_with(FILE_PATH));
        assert_eq!(ensure.method, "GET");
        assert!(ensure.url.ends_with(&format!("/1.0/instances/{name}")));
        assert_eq!(retry.method, method);
        assert_eq!(retry.url, attempt.url);
        assert_eq!(retry.body, attempt.body);
    }
}

#[tokio::test]
async fn warm_file_does_not_retry_a_missing_path_or_ambiguous_write() {
    for (tool, method, status, message) in [
        ("read_file", "GET", 404, "file does not exist"),
        ("write_file", "POST", 404, "file does not exist"),
        ("write_file", "POST", 500, "connection lost writing file"),
    ] {
        let host = FakeHost::default();
        let gate = Gate::default();
        let sid = "ses-file-error";
        setup_warm_instance(&host, &gate, sid).await;
        host.set_http_json(
            method,
            FILE_PATH,
            status,
            json!({
                "type": "error", "error": message, "error_code": status
            }),
        );
        host.http_calls.lock().unwrap().clear();

        let err = api::dispatch(
            &host,
            &gate,
            SERVICE,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": sid,
                "tool_name": tool,
                "arguments": { "path": "test.txt", "content": "ready" }
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "incus_http");
        assert!(err.message.contains(message));
        let calls = host.http_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, method);
        assert!(calls[0].url.ends_with(FILE_PATH));
    }
}
