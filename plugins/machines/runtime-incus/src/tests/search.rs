use super::*;

#[tokio::test]
async fn search_files_keeps_literal_query_and_distinguishes_miss_from_error() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-search";
    let name = setup_running_instance(&host, &gate, sid).await;
    let exec_path = format!("/1.0/instances/{name}/exec");
    let query = " [a-z].* 'Foo' ";
    let path = "dir's name ";
    let command = r"grep -F -rin -- ' [a-z].* '\''Foo'\'' ' '/workspace/dir'\''s name '";

    for (code, stdout, stderr) in [
        (0, "file:2: [A-Z].* 'foo' \n", ""),
        (1, "", ""),
        (2, "", "grep: missing directory\n"),
    ] {
        host.set_http_json(
            "POST",
            &exec_path,
            200,
            json!({ "type": "sync", "metadata": { "return": code } }),
        );
        host.set_http_text(
            "GET",
            CAPTURE_URL,
            200,
            &capture_body(code, stdout.as_bytes(), stderr.as_bytes()),
        );
        let result: InvokeToolRes = decode(
            dispatch_ok(
                &host,
                &gate,
                METHOD_SANDBOX_INVOKE_TOOL,
                json!({
                    "session_id": sid,
                    "tool_name": "search_files",
                    "arguments": { "query": query, "path": path },
                }),
            )
            .await,
        )
        .unwrap();
        assert_eq!(result.ok, code < 2);
        assert_eq!(result.exit_code, Some(code));
        assert_eq!(result.output, format!("{stdout}{stderr}"));
        let calls = host.http_calls.lock().unwrap();
        let req = calls
            .iter()
            .rev()
            .find(|r| r.url.contains(&exec_path))
            .unwrap();
        let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
        let script = body["command"][2].as_str().unwrap();
        assert!(script.contains(&format!("sh -lc {} >", crate::tools::shell_quote(command))));
    }
}

#[tokio::test]
async fn search_files_rejects_multiline_and_nul_queries_before_exec() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-search-invalid";
    setup_running_instance(&host, &gate, sid).await;
    for query in ["a\nb", "a\0b"] {
        let result: InvokeToolRes = decode(
            dispatch_ok(
                &host,
                &gate,
                METHOD_SANDBOX_INVOKE_TOOL,
                json!({
                    "session_id": sid,
                    "tool_name": "search_files",
                    "arguments": { "query": query },
                }),
            )
            .await,
        )
        .unwrap();
        assert!(!result.ok);
        assert!(
            result
                .output
                .contains("one line of literal text without NUL")
        );
    }
    assert!(
        !host
            .http_calls
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.url.contains("/exec"))
    );
}
