use super::*;
use crate::manifest::{CONFIG_KEY, DEFAULT_WORKSPACE_DIR, NAMESPACE};

mod rollback;

#[tokio::test]
async fn cold_adoption_retries_workspace_setup_after_failed_initial_prep() {
    assert_workspace_setup_retries(false).await;
}

#[tokio::test]
async fn cold_adoption_retries_workspace_setup_after_failed_replacement() {
    assert_workspace_setup_retries(true).await;
}

async fn assert_workspace_setup_retries(previously_tracked: bool) {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-create-without-workspace";
    let name = if previously_tracked {
        setup_running_instance(&host, &gate, sid).await
    } else {
        dispatch_ok(&host, &gate, "configure", configure_payload()).await;
        instance_name_for_session(sid)
    };
    let instance_path = format!("/1.0/instances/{name}");
    let previous_activity = api::load_instance(&host, sid).await.unwrap();
    mock_existing_with_failed_workspace(&host, &instance_path, &name);
    let req = json!({ "session_id": sid });

    let error = api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_ENSURE, req.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, "incus_workspace");
    assert!(ready(&host, sid).is_none());
    assert_eq!(
        api::load_instance(&host, sid).await.unwrap(),
        previous_activity
    );
    assert!(
        !host
            .http_calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.method == "PUT" || call.method == "DELETE")
    );
    if let Some(mut late_activity) = previous_activity {
        late_activity.last_active_ms = 30;
        api::save_instance(&host, &gate, &late_activity)
            .await
            .unwrap();
        assert!(ready(&host, sid).is_none());
    }
    host.http_calls.lock().unwrap().clear();

    assert_retry_then_tracked_ensure(&host, &gate, &name, &instance_path, req).await;
}

async fn assert_retry_then_tracked_ensure(
    host: &FakeHost,
    gate: &Gate,
    name: &str,
    instance_path: &str,
    req: Value,
) {
    let adopted: SandboxEnsureRes =
        decode(dispatch_ok(host, gate, METHOD_SANDBOX_ENSURE, req.clone()).await).unwrap();
    assert!(adopted.ready);
    assert_eq!(
        adopted.instance_id,
        Some(format!("{name}@2026-12-03T00:00:00Z"))
    );
    let calls = std::mem::take(&mut *host.http_calls.lock().unwrap());
    assert_adoption_runs_workspace_setup(&calls, instance_path, "/workspace");

    dispatch_ok(host, gate, METHOD_SANDBOX_ENSURE, req).await;
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "GET");
    assert!(calls[0].url.ends_with(instance_path));
}

fn mock_existing_with_failed_workspace(host: &FakeHost, instance_path: &str, name: &str) {
    let exec_path = format!("{instance_path}/exec");
    host.set_instance_json(
        name,
        json!({ "type": "sync", "metadata": { "name": name, "status": "Running", "type": "container", "created_at": "2026-12-03T00:00:00Z" } }),
    );
    host.push_http_once(
        "POST",
        &exec_path,
        200,
        r#"{"type":"sync","metadata":{"return":0}}"#,
    );
    host.push_http_once(
        "GET",
        CAPTURE_URL,
        200,
        &capture_body(1, b"", b"mkdir failed"),
    );
    mock_workspace_setup(host, instance_path);
}

fn assert_adoption_runs_workspace_setup(calls: &[HttpRequest], instance_path: &str, dir: &str) {
    let [get, exec, result] = calls else {
        panic!("adoption must find the instance and run workspace setup");
    };
    assert_eq!(get.method, "GET");
    assert!(get.url.ends_with(instance_path));
    assert_eq!(exec.method, "POST");
    assert!(exec.url.ends_with(&format!("{instance_path}/exec")));
    let body: Value = serde_json::from_str(exec.body.as_deref().unwrap()).unwrap();
    let mkdir = format!("mkdir -p -- {}", crate::tools::shell_quote(dir));
    assert!(
        body["command"][2]
            .as_str()
            .unwrap()
            .contains(&crate::tools::shell_quote(&mkdir))
    );
    assert_eq!(result.method, "GET");
    assert!(result.url.contains(CAPTURE_URL));
}

fn ready(host: &FakeHost, sid: &str) -> Option<Value> {
    host.store
        .lock()
        .unwrap()
        .get(&(NAMESPACE.to_owned(), format!("ready:{sid}")))
        .cloned()
}

fn mock_workspace_setup(host: &FakeHost, instance_path: &str) {
    host.set_http_json(
        "POST",
        &format!("{instance_path}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.mock_capture(0, "");
}

#[tokio::test]
async fn changing_workspace_on_the_same_instance_requires_preparing_the_new_path() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-workspace-changed";
    let name = setup_running_instance(&host, &gate, sid).await;
    let instance_path = format!("/1.0/instances/{name}");
    let mut config = configure_payload();
    config["workspace_dir"] = json!(" /new-workspace ");
    dispatch_ok(&host, &gate, "configure", config).await;
    mock_workspace_setup(&host, &instance_path);
    host.http_calls.lock().unwrap().clear();
    dispatch_ok(
        &host,
        &gate,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": sid }),
    )
    .await;
    assert!(ready(&host, sid).is_some());
    assert_eq!(
        api::load_config(&host).await.unwrap().workspace_dir,
        "/new-workspace"
    );
    assert_adoption_runs_workspace_setup(
        &host.http_calls.lock().unwrap(),
        &instance_path,
        "/new-workspace",
    );
}

#[tokio::test]
async fn switching_projects_invalidates_readiness_before_a_warm_command() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-project-changed";
    let other = "ses-other-project-changed";
    let name = setup_running_instance(&host, &gate, sid).await;
    setup_running_instance(&host, &gate, other).await;
    assert!(ready(&host, sid).is_some());
    assert!(ready(&host, other).is_some());

    let mut config = configure_payload();
    config["project"] = json!("next");
    dispatch_ok(&host, &gate, "configure", config).await;
    assert!(ready(&host, sid).is_none());
    assert!(ready(&host, other).is_none());
    let instance_path = format!("/1.0/instances/{name}");
    mock_workspace_setup(&host, &instance_path);
    host.http_calls.lock().unwrap().clear();

    dispatch_ok(&host, &gate, METHOD_SANDBOX_INVOKE_TOOL, json!({
        "session_id": sid, "tool_name": "run_command", "arguments": { "command": "echo user-command" },
    })).await;
    let calls = host.http_calls.lock().unwrap();
    let [get, setup, setup_result, command, command_result] = calls.as_slice() else {
        panic!("expected instance lookup and workspace setup before user exec");
    };
    assert!(calls.iter().all(|call| call.url.contains("project=next")));
    assert_eq!(
        calls
            .iter()
            .map(|call| call.method.as_str())
            .collect::<Vec<_>>(),
        ["GET", "POST", "GET", "POST", "GET"]
    );
    assert!(get.url.contains(&instance_path));
    assert!(setup.body.as_deref().unwrap().contains("mkdir -p"));
    assert!(setup_result.url.contains(CAPTURE_URL));
    assert!(
        command
            .body
            .as_deref()
            .unwrap()
            .contains("echo user-command")
    );
    assert!(command_result.url.contains(CAPTURE_URL));
    assert!(ready(&host, sid).is_some());
}

#[tokio::test]
async fn a_blank_workspace_uses_the_default_on_mount_and_configure() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let mut config = configure_payload();
    config["workspace_dir"] = json!("  ");
    crate::store::put(&host, NAMESPACE, CONFIG_KEY, &config)
        .await
        .unwrap();

    api::mount(&host).await.unwrap();
    assert_eq!(
        api::load_config(&host).await.unwrap().workspace_dir,
        DEFAULT_WORKSPACE_DIR
    );

    dispatch_ok(&host, &gate, "configure", config).await;
    let saved: Value = crate::store::get(&host, NAMESPACE, CONFIG_KEY)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved["workspace_dir"], DEFAULT_WORKSPACE_DIR);
}

#[tokio::test]
async fn legacy_activity_is_visible_but_does_not_prove_readiness() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-legacy-activity";
    let name = setup_running_instance(&host, &gate, sid).await;
    crate::readiness::forget(&host, sid).await.unwrap();
    let cap: SandboxCapacityRes =
        decode(dispatch_ok(&host, &gate, METHOD_SANDBOX_CAPACITY, Value::Null).await).unwrap();
    assert_eq!(cap.active_sessions, 1);
    let instance_path = format!("/1.0/instances/{name}");
    mock_workspace_setup(&host, &instance_path);
    dispatch_ok(
        &host,
        &gate,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": sid }),
    )
    .await;
    assert!(ready(&host, sid).is_some());
    assert_adoption_runs_workspace_setup(
        &host.http_calls.lock().unwrap(),
        &instance_path,
        "/workspace",
    );
}

#[tokio::test]
async fn missing_physical_identity_can_never_publish_ready() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let sid = "ses-without-physical-identity";
    let name = setup_running_instance(&host, &gate, sid).await;
    let instance_path = format!("/1.0/instances/{name}");
    host.set_instance_json(
        &name,
        json!({ "type": "sync", "metadata": { "name": name, "status": "Running" } }),
    );
    mock_workspace_setup(&host, &instance_path);
    let error = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": sid }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "incus_instance_identity");
    assert!(ready(&host, sid).is_none());
}
