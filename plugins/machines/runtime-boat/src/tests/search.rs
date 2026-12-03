use super::*;

#[test]
fn search_files_uses_exec_literal_flags_and_distinguishes_status() {
    let host = FakeHost::default();
    configure_host(&host);
    host.set_http(
        "POST",
        "/sandboxes",
        200,
        json!({ "id": "bx_search", "status": "ready" }),
    );
    host.set_http(
        "GET",
        "/sandboxes/bx_search",
        200,
        json!({ "id": "bx_search", "status": "running" }),
    );
    let exec_path = "/sandboxes/bx_search/commands";
    let invoke = || {
        call(
            &host,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "s-search",
                "tool_name": "search_files",
                "arguments": { "query": " [a-z].* 'Foo' ", "path": "dir's name " },
            }),
        )
    };

    for (code, stdout, stderr) in [
        (0, "file:2: [A-Z].* 'foo' \n", ""),
        (1, "", ""),
        (2, "", "grep: missing directory\n"),
    ] {
        host.set_http(
            "POST",
            exec_path,
            200,
            json!({ "exitCode": code, "stdout": stdout, "stderr": stderr }),
        );
        let result: InvokeToolRes = decode(invoke().unwrap()).unwrap();
        assert_eq!(result.ok, code < 2);
        assert_eq!(result.exit_code, Some(code));
        assert_eq!(result.output, format!("{stdout}{stderr}"));
    }
    host.set_http("POST", exec_path, 200, json!({ "stderr": "no status" }));
    let err = invoke().unwrap_err();
    assert_eq!(err.code, "boat_exec_status");
    assert!(err.message.contains("no status"));

    let calls = host.http_calls.lock().unwrap();
    let mut execs = 0;
    for req in calls.iter().filter(|r| r.url.ends_with(exec_path)) {
        execs += 1;
        let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["stream"], false);
        assert_eq!(
            body["command"],
            r"grep -F -rin -- ' [a-z].* '\''Foo'\'' ' '/home/user/workspace/dir'\''s name '"
        );
    }
    assert_eq!(execs, 4);
    assert!(!calls.iter().any(|r| r.url.contains("/files/search")));
}
