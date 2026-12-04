use super::*;

const SESSION: &str = "ses-rollback-create";

async fn mock_new_guest(host: &FakeHost, gate: &Gate) -> String {
    dispatch_ok(host, gate, "configure", configure_payload()).await;
    let name = instance_name_for_session(SESSION);
    host.mock_new_instance(&name);
    mock_workspace_setup(host, &format!("/1.0/instances/{name}"));
    name
}

async fn ensure_fails(host: &FakeHost, gate: &Gate) -> HostError {
    let err = api::dispatch(
        host,
        gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": SESSION }),
    )
    .await
    .unwrap_err();
    assert!(ready(host, SESSION).is_none());
    assert!(api::load_instance(host, SESSION).await.unwrap().is_none());
    err
}

#[tokio::test]
async fn failed_first_prep_removes_the_new_guest_before_returning_the_original_error() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = mock_new_guest(&host, &gate).await;
    host.set_http_text(
        "GET",
        CAPTURE_URL,
        200,
        &capture_body(1, b"", b"mkdir failed"),
    );
    let err = ensure_fails(&host, &gate).await;
    assert_eq!(err.code, "incus_workspace");
    assert_eq!(
        err.message,
        "failed to create workspace directory /workspace: mkdir failed"
    );
    let calls = host.http_calls.lock().unwrap();
    let [absent, create, observe, exec, result, stop, delete] = calls.as_slice() else {
        panic!("expected first create, failed prep, stop and delete: {calls:?}");
    };
    assert_eq!(absent.url, observe.url);
    assert_eq!(create.method, "POST");
    assert!(create.url.ends_with("/1.0/instances"));
    assert!(exec.url.ends_with("/exec"));
    assert!(result.url.contains(CAPTURE_URL));
    assert_eq!(stop.method, "PUT");
    assert!(stop.url.ends_with(&format!("/{name}/state")));
    assert_eq!(delete.method, "DELETE");
    assert_eq!(delete.url, observe.url);
}

#[tokio::test]
async fn rollback_failure_reports_the_guest_and_cleanup_failure_without_hiding_prep_error() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = mock_new_guest(&host, &gate).await;
    host.set_http_text(
        "GET",
        CAPTURE_URL,
        200,
        &capture_body(1, b"", b"mkdir failed"),
    );
    host.set_http_text("PUT", "/state", 500, "stop failed");
    host.set_http_text(
        "DELETE",
        &format!("/1.0/instances/{name}"),
        500,
        "delete failed",
    );
    let err = ensure_fails(&host, &gate).await;
    assert_eq!(err.code, "incus_workspace");
    assert!(err.message.contains("mkdir failed"));
    assert!(err.message.contains(&name));
    assert!(err.message.contains("delete failed"));
    assert_eq!(
        *host.logs.lock().unwrap(),
        vec![(
            "warn".to_owned(),
            format!("Incus guest {name} rollback failed [incus_http]")
        )]
    );
}

#[tokio::test]
async fn failed_ready_or_instance_write_rolls_back_without_published_state() {
    for key in [format!("ready:{SESSION}"), api::instance_key(SESSION)] {
        let host = FakeHost::default();
        let gate = Gate::default();
        let name = mock_new_guest(&host, &gate).await;
        *host.reject_put.lock().unwrap() = Some(key);
        let err = ensure_fails(&host, &gate).await;
        assert_eq!(err.code, "test_write_failed");
        let calls = host.http_calls.lock().unwrap();
        let delete = calls.last().unwrap();
        assert_eq!(delete.method, "DELETE");
        assert!(delete.url.ends_with(&format!("/1.0/instances/{name}")));
    }
}

#[tokio::test]
async fn rollback_in_the_new_project_preserves_the_previous_projects_record() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, SESSION).await;
    let old_record = api::load_instance(&host, SESSION).await.unwrap().unwrap();
    let mut config = configure_payload();
    config["project"] = json!("project-b");
    dispatch_ok(&host, &gate, "configure", config).await;
    host.mock_new_instance(&name);
    host.set_instance_json(
        &name,
        instance_envelope(&name, "Running", "2026-12-03T00:00:00Z"),
    );
    mock_workspace_setup(&host, &format!("/1.0/instances/{name}"));
    host.set_http_text(
        "GET",
        CAPTURE_URL,
        200,
        &capture_body(1, b"", b"mkdir failed"),
    );

    let err = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": SESSION }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "incus_workspace");
    assert!(ready(&host, SESSION).is_none());
    assert_eq!(
        api::load_instance(&host, SESSION).await.unwrap(),
        Some(old_record)
    );
    let calls = host.http_calls.lock().unwrap();
    let deletes: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "DELETE")
        .collect();
    let [delete] = deletes.as_slice() else {
        panic!("expected exactly one rollback DELETE: {calls:?}");
    };
    assert!(
        delete
            .url
            .ends_with(&format!("/1.0/instances/{name}?project=project-b"))
    );
}

#[tokio::test]
async fn queued_create_never_requests_stop_or_rollback() {
    let host = FakeHost::default();
    let gate = Gate::default();
    mock_new_guest(&host, &gate).await;
    host.push_http_reply(
        "POST",
        FixtureUrl::ExactPath("/1.0/instances".to_owned()),
        202,
        r#"{"type":"async", "operation":"/1.0/operations/pending-create"}"#,
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/pending-create/wait",
        200,
        json!({"type":"sync", "metadata":{"status_code":103, "err":""}}),
    );
    let err = ensure_fails(&host, &gate).await;
    assert_eq!(err.code, "incus_operation_unconfirmed");
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[2].url.contains("/pending-create/wait"));
}
