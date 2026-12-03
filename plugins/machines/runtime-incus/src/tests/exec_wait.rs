use super::*;

#[tokio::test]
async fn a_still_running_incus_operation_is_not_a_successful_exec() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-exec-wait";
    let name = setup_running_instance(&host, &gate, sid).await;
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-exec" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-exec/wait",
        200,
        json!({
            "type": "sync",
            "status_code": 200,
            "metadata": {
                "id": "op-exec",
                "status": "Running",
                "status_code": 103,
                "metadata": null,
                "err": ""
            }
        }),
    );

    let error = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({
            "session_id": sid,
            "tool_name": "run_command",
            "arguments": { "command": "sleep 90; echo done" }
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "incus_exec_no_exit_status");
}
