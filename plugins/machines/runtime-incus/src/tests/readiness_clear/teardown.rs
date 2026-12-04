use super::*;
use crate::readiness;

async fn assert_clear_refused(host: &ClearHost, gate: &Gate, code: &str, methods: &[&str]) {
    let activity = host.instance().unwrap();
    host.inner.http_calls.lock().unwrap().clear();
    let error = api::dispatch(host, gate, SERVICE, "clear", json!({"session_id":SESSION}))
        .await
        .unwrap_err();
    assert_eq!(error.code, code, "{error:?}");
    assert_eq!(host.ready(), None);
    assert_eq!(host.instance(), Some(activity));
    assert_eq!(
        host.inner
            .http_calls
            .lock()
            .unwrap()
            .iter()
            .map(|req| req.method.as_str())
            .collect::<Vec<_>>(),
        methods,
    );
}

async fn dispatch_ok_clear(host: &ClearHost, gate: &Gate) {
    let cleared: ClearRes = decode(
        api::dispatch(host, gate, SERVICE, "clear", json!({"session_id":SESSION}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cleared.cleared);
}

#[tokio::test]
async fn failed_first_prep_leaves_a_clearable_record_but_no_warm_path() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = instance_name_for_session(SESSION);
    dispatch_ok(&host.inner, &gate, "configure", configure_payload()).await;
    host.inner.mock_new_instance(&name);
    host.inner.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        json!({"type":"sync", "metadata":{"return":0}}),
    );
    host.inner.mock_capture(1, "mkdir failed");
    let error = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({"session_id":SESSION}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "incus_workspace");
    assert!(readiness::awake(&host, SESSION).await.unwrap().is_none());
    let record = host.instance().unwrap();
    assert_eq!(record["instance_name"], name);
    assert_eq!(record["created_at"], CREATED_AT);
    host.inner.mock_stopped_without_snapshots(&name, CREATED_AT);
    dispatch_ok_clear(&host, &gate).await;
    assert_eq!(host.instance(), None);
    assert_eq!(
        *host.delete_state.lock().unwrap(),
        vec![(None, Some(record))]
    );
}

#[tokio::test]
async fn clear_refuses_a_saved_name_that_does_not_belong_to_the_session() {
    let host = ClearHost::default();
    let gate = Gate::default();
    setup_running_instance(&host.inner, &gate, SESSION).await;
    let mut record = api::load_instance(&host, SESSION).await.unwrap().unwrap();
    record.instance_name = "another-guest".to_owned();
    api::save_instance(&host, &gate, &record).await.unwrap();
    assert_clear_refused(&host, &gate, "incus_clear_identity_mismatch", &[]).await;
}

#[tokio::test]
async fn clear_refuses_a_replacement_observed_after_stop() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    for (reported_name, stamp) in [
        ("different-name", CREATED_AT),
        (name.as_str(), "2026-12-03T00:00:00Z"),
        (name.as_str(), "0001-01-01T00:00:00Z"),
    ] {
        host.inner
            .set_instance_json(&name, instance_envelope(reported_name, "Stopped", stamp));
        assert_clear_refused(
            &host,
            &gate,
            "incus_clear_identity_mismatch",
            &["PUT", "GET"],
        )
        .await;
    }
}

#[tokio::test]
async fn clear_refuses_configured_snapshot_parent_before_sending_http() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    let mut config = configure_payload();
    config["base_snapshot"] = json!(format!("{name}/golden"));
    dispatch_ok(&host.inner, &gate, "configure", config).await;
    assert_clear_refused(&host, &gate, "incus_clear_snapshot_source", &[]).await;
}

#[tokio::test]
async fn clear_refuses_snapshots_added_during_stop_or_failed_snapshot_lookup() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    let path = format!("/1.0/instances/{name}/snapshots");
    host.inner.mock_stopped_without_snapshots(&name, CREATED_AT);
    *host.snapshot_on_stop.lock().unwrap() = Some(path.clone());
    assert_clear_refused(
        &host,
        &gate,
        "incus_clear_has_snapshots",
        &["PUT", "GET", "GET"],
    )
    .await;
    host.inner
        .set_http_text("GET", &path, 500, "snapshot lookup failed");
    assert_clear_refused(&host, &gate, "incus_http", &["PUT", "GET", "GET"]).await;
}

#[tokio::test]
async fn clear_does_not_delete_if_guest_is_not_confirmed_stopped() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    host.inner
        .push_http_once("PUT", "/state", 500, "stop failed");
    assert_clear_refused(&host, &gate, "incus_http", &["PUT", "GET"]).await;
    for status in ["Running", "Stopping", "Unknown"] {
        host.inner.mock_incus_instance(&name, status);
        assert_clear_refused(&host, &gate, "incus_clear_not_stopped", &["PUT", "GET"]).await;
    }
}

#[tokio::test]
async fn clear_retains_the_record_when_delete_is_unconfirmed() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    host.inner.mock_stopped_without_snapshots(&name, CREATED_AT);
    host.inner.set_http_json(
        "DELETE",
        &format!("/1.0/instances/{name}"),
        202,
        json!({"type":"async", "operation":"/1.0/operations/pending-delete"}),
    );
    host.inner.set_http_json(
        "GET",
        "/1.0/operations/pending-delete/wait",
        200,
        json!({"type":"sync", "metadata":{"status_code":103, "err":""}}),
    );
    assert_clear_refused(
        &host,
        &gate,
        "incus_operation_unconfirmed",
        &["PUT", "GET", "GET", "DELETE", "GET"],
    )
    .await;
}

#[tokio::test]
async fn stop_error_does_not_block_clearing_a_stopped_or_absent_guest() {
    for absent in [false, true] {
        let host = ClearHost::default();
        let gate = Gate::default();
        let name = setup_running_instance(&host.inner, &gate, SESSION).await;
        host.inner.mock_stopped_without_snapshots(&name, CREATED_AT);
        if absent {
            host.inner
                .push_http_reply("GET", instance_url(&name), 404, "{}");
        }
        host.inner
            .push_http_once("PUT", "/state", 400, "not running");
        dispatch_ok_clear(&host, &gate).await;
        assert_eq!(host.instance(), None);
        assert_eq!(host.delete_state.lock().unwrap().is_empty(), absent);
    }
}
