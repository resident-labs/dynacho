use super::*;

#[tokio::test]
async fn file_listing_and_shell_default_to_the_same_workspace() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let session_id = "ses-workspace";
    let instance = setup_running_instance(&host, &gate, session_id).await;
    let exec_path = format!("/1.0/instances/{instance}/exec");
    host.set_http_json(
        "POST",
        &exec_path,
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.mock_capture(0, "workspace probe\n");

    for (tool_name, arguments, command) in [
        ("list_files", json!({}), "ls -la -- '/workspace'"),
        ("run_command", json!({ "command": "pwd" }), "pwd"),
    ] {
        let result: InvokeToolRes = decode(
            dispatch_ok(
                &host,
                &gate,
                METHOD_SANDBOX_INVOKE_TOOL,
                json!({ "session_id": session_id, "tool_name": tool_name, "arguments": arguments }),
            )
            .await,
        )
        .unwrap();
        assert!(result.ok, "{tool_name}: {result:?}");
        if tool_name == "list_files" {
            assert_eq!(result.file_path.as_deref(), Some("/workspace"));
        }
        let calls = host.http_calls.lock().unwrap();
        let request = calls
            .iter()
            .rev()
            .find(|r| r.url.contains(&exec_path))
            .unwrap();
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["cwd"], "/workspace", "{tool_name}");
        let script = body["command"][2].as_str().unwrap();
        assert!(script.contains(&format!("sh -lc {} >", crate::tools::shell_quote(command))));
    }
}
