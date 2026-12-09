use std::sync::atomic::{AtomicBool, Ordering};

use dyna_machines_contracts::TOPIC_BOX_LIFECYCLE;
use nacho_contracts::session::{GetSessionReq, GetSessionRes, SessionKind, SessionMeta};
use nacho_contracts::topics;

use crate::activity::Activity;
use crate::compute;

use super::*;

const SID: &str = "ses-owner";
const SIBLING: &str = "ses-sibling";
const NEXT_CREATION: &str = "2026-12-03T00:00:00Z";

#[derive(Default)]
pub(super) struct SessionLog {
    mounted: AtomicBool,
    reject_append: AtomicBool,
    calls: Mutex<Vec<(String, Value)>>,
}

impl SessionLog {
    pub(super) fn call(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), input.clone()));
        if !self.mounted.load(Ordering::Relaxed) {
            return Err(HostError::new("test_log_missing", method));
        }
        match method {
            "get_session" => {
                let GetSessionReq { id } = decode(input)?;
                let session = matches!(id.as_str(), SID | SIBLING).then(|| SessionMeta {
                    id,
                    title: "Test session".to_owned(),
                    parent_session_id: None,
                    forked_from_seq: None,
                    kind: SessionKind::Thread,
                });
                crate::host::encode(&GetSessionRes { session })
            }
            "append_event" if !self.reject_append.load(Ordering::Relaxed) => Ok(Value::Null),
            _ => Err(HostError::new("test_log_rejected", method)),
        }
    }

    fn assert_rows(&self, texts: &[&str]) {
        let calls = self.calls.lock().unwrap();
        let expected: Vec<_> = texts
            .iter()
            .flat_map(|text| {
                [
                    ("get_session".to_owned(), json!({ "id": SID })),
                    (
                        "append_event".to_owned(),
                        json!({
                            "session_id": SID, "kind": "activity", "payload": { "text": text },
                        }),
                    ),
                ]
            })
            .collect();
        assert_eq!(*calls, expected);
    }
}

fn lifecycle(host: &FakeHost) -> Vec<Value> {
    host.emitted
        .lock()
        .unwrap()
        .iter()
        .filter(|(topic, _)| topic == TOPIC_BOX_LIFECYCLE)
        .map(|(_, data)| data.clone())
        .collect()
}

fn change(change: &str) -> Value {
    json!({ "session_id": SID, "change": change })
}

async fn configured() -> (FakeHost, Gate, String) {
    let host = FakeHost::default();
    host.session_log.mounted.store(true, Ordering::Relaxed);
    let gate = Gate::default();
    dispatch_ok(&host, &gate, "configure", configure_payload()).await;
    let name = instance_name_for_session(SID);
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.mock_capture(0, "");
    (host, gate, name)
}

async fn ensure(host: &FakeHost, gate: &Gate, sid: &str) -> SandboxEnsureRes {
    decode(
        dispatch_ok(
            host,
            gate,
            METHOD_SANDBOX_ENSURE,
            json!({ "session_id": sid }),
        )
        .await,
    )
    .unwrap()
}

fn state_wait(host: &FakeHost, metadata: Value) {
    host.set_http_json(
        "PUT",
        "/state",
        202,
        json!({
            "type": "async", "operation": "/1.0/operations/op-state",
        }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-state/wait",
        200,
        json!({
            "type": "sync", "status_code": 200, "metadata": metadata,
        }),
    );
}

#[tokio::test]
async fn creation_logs_started_after_prepare_but_warm_calls_are_quiet() {
    let (host, gate, name) = configured().await;
    host.mock_new_instance(&name);
    assert!(ensure(&host, &gate, SID).await.ready);
    assert!(ensure(&host, &gate, SID).await.ready);
    let req =
        json!({ "session_id": SID, "tool_name": "run_command", "arguments": { "command": "pwd" } });
    dispatch_ok(&host, &gate, METHOD_SANDBOX_INVOKE_TOOL, req).await;
    host.session_log
        .assert_rows(&["Preparing box", "Box started"]);
    assert!(host.emitted.lock().unwrap().iter().any(|(t, _)| t == topics::UI_UPDATED));
    assert_eq!(lifecycle(&host), [change("started")]);
}

#[tokio::test]
async fn cold_adoption_is_quiet_and_same_name_replacement_only_logs_replaced() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    assert!(ensure(&host, &gate, SID).await.ready);
    host.session_log.assert_rows(&[]);

    host.set_instance_json(&name, instance_envelope(&name, "Running", NEXT_CREATION));
    let res = ensure(&host, &gate, SID).await;
    assert_eq!(res.instance_id, Some(format!("{name}@{NEXT_CREATION}")));
    assert!(ensure(&host, &gate, SID).await.ready);
    host.session_log.assert_rows(&["Box replaced"]);
}

#[tokio::test]
async fn changed_project_or_clear_cannot_prove_a_replacement() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    let mut config = configure_payload();
    config["project"] = json!("another-project");
    dispatch_ok(&host, &gate, "configure", config).await;
    host.set_instance_json(&name, instance_envelope(&name, "Running", NEXT_CREATION));
    ensure(&host, &gate, SID).await;
    state_wait(&host, json!({ "status_code": 200, "err": "" }));
    host.mock_stopped_without_snapshots(&name, NEXT_CREATION);
    dispatch_ok(&host, &gate, "clear", json!({ "session_id": SID })).await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    host.session_log.assert_rows(&[]);
}

#[tokio::test]
async fn restarting_a_prepared_box_logs_preparing_and_started() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    host.mock_incus_instance(&name, "Stopped");
    assert!(ensure(&host, &gate, SID).await.ready);
    host.session_log
        .assert_rows(&["Preparing box", "Box started"]);
    assert_eq!(lifecycle(&host), [change("started")]);
}

#[tokio::test]
async fn operation_failure_or_failed_readiness_write_does_not_log_started() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Stopped");
    state_wait(
        &host,
        json!({ "status_code": 400, "err": "private operation error" }),
    );
    let req = json!({ "session_id": SID });
    let result = api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_ENSURE, req.clone()).await;
    assert_eq!(result.unwrap_err().code, "incus_operation");

    state_wait(&host, json!({ "status_code": 200, "err": "" }));
    *host.reject_put.lock().unwrap() = Some(format!("ready:{SID}"));
    let result = api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_ENSURE, req).await;
    assert_eq!(result.unwrap_err().code, "test_write_failed");
    host.session_log
        .assert_rows(&["Preparing box", "Preparing box"]);
    assert!(lifecycle(&host).is_empty());
}

#[tokio::test]
async fn unknown_session_and_missing_log_never_attempt_append() {
    let (host, gate, name) = configured().await;
    let unknown = "ses-unregistered";
    let other_name = instance_name_for_session(unknown);
    host.mock_new_instance(&other_name);
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{other_name}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    assert!(ensure(&host, &gate, unknown).await.ready);

    host.session_log.mounted.store(false, Ordering::Relaxed);
    host.mock_new_instance(&name);
    assert!(ensure(&host, &gate, SID).await.ready);
    assert_eq!(
        *host.session_log.calls.lock().unwrap(),
        [
            ("get_session".to_owned(), json!({ "id": unknown })),
            ("get_session".to_owned(), json!({ "id": unknown })),
            ("get_session".to_owned(), json!({ "id": SID })),
            ("get_session".to_owned(), json!({ "id": SID })),
        ]
    );
}

#[tokio::test]
async fn failed_appends_are_not_retried_and_do_not_change_ensure_or_sleep() {
    let (host, gate, name) = configured().await;
    host.session_log
        .reject_append
        .store(true, Ordering::Relaxed);
    host.mock_new_instance(&name);
    assert!(ensure(&host, &gate, SID).await.ready);
    state_wait(&host, json!({ "status_code": 200, "err": "" }));
    manual_stop(&host, &gate).await;
    host.session_log
        .assert_rows(&["Preparing box", "Box started", "Box stopped"]);
    assert_eq!(lifecycle(&host), [change("started"), change("stopped")]);
}

async fn manual_stop(host: &FakeHost, gate: &Gate) {
    let res: ComputeStatus =
        decode(dispatch_ok(host, gate, "sleep_compute", json!({ "session_id": SID })).await)
            .unwrap();
    assert_eq!(res.state, ComputeState::Sleeping);
}

#[tokio::test]
async fn manual_bulk_and_idle_stops_log_once() {
    for mode in ["sleep_compute", "sleep_all", "idle"] {
        let (host, gate, name) = configured().await;
        host.mock_incus_instance(&name, "Running");
        ensure(&host, &gate, SID).await;
        *host.now_ms.lock().unwrap() = 400_000;
        state_wait(&host, json!({ "status_code": 200, "err": "" }));
        assert_stop_mode(&host, &gate, mode, 1).await;
        assert!(!api::load_instance(&host, SID).await.unwrap().unwrap().awake);
        assert_stop_mode(&host, &gate, mode, 0).await;
        let label = if mode == "idle" {
            "Box stopped · idle"
        } else {
            "Box stopped"
        };
        host.session_log.assert_rows(&[label]);
        assert_eq!(lifecycle(&host), [change("stopped")]);
    }
}

async fn assert_stop_mode(host: &FakeHost, gate: &Gate, mode: &str, expected: u32) {
    match mode {
        "sleep_compute" => manual_stop(host, gate).await,
        "idle" => assert_eq!(sweep::sweep_idle(host, gate).await, expected),
        method => {
            let result = dispatch_ok(host, gate, method, Value::Null).await;
            assert_eq!(result["data"]["stopped"], expected);
        }
    }
}

#[tokio::test]
async fn failed_manual_stop_preserves_the_sleep_result_without_logging() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    host.set_http_json("PUT", "/state", 404, json!({}));
    manual_stop(&host, &gate).await;
    assert!(!api::load_instance(&host, SID).await.unwrap().unwrap().awake);
    host.session_log.assert_rows(&[]);
    assert!(lifecycle(&host).is_empty());
}

#[tokio::test]
async fn successful_remote_stop_without_a_committed_record_does_not_log_stopped() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    state_wait(&host, json!({ "status_code": 200, "err": "" }));
    *host.reject_put.lock().unwrap() = Some(api::instance_key(SID));
    let result = api::dispatch(
        &host,
        &gate,
        SERVICE,
        "sleep_compute",
        json!({ "session_id": SID }),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "test_write_failed");
    assert_stop_mode(&host, &gate, "sleep_all", 1).await;
    host.session_log.assert_rows(&[]);
    assert!(lifecycle(&host).is_empty());
}

#[tokio::test]
async fn unconfirmed_restart_is_an_error_without_started_log_or_notice() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    host.mock_incus_instance(&name, "Stopped");
    state_wait(&host, json!({ "status_code": 103, "err": "" }));
    let req = json!({ "session_id": SID });
    let result = api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_ENSURE, req).await;
    assert_eq!(result.unwrap_err().code, "incus_operation_unconfirmed");
    host.session_log.assert_rows(&["Preparing box"]);
    assert!(lifecycle(&host).is_empty());
}

#[tokio::test]
async fn unconfirmed_stop_stays_awake_without_log_or_notice() {
    for mode in ["sleep_compute", "sleep_all", "idle"] {
        let (host, gate, name) = configured().await;
        host.mock_incus_instance(&name, "Running");
        ensure(&host, &gate, SID).await;
        *host.now_ms.lock().unwrap() = 400_000;
        state_wait(&host, json!({ "status_code": 103, "err": "" }));
        assert_stop_mode(&host, &gate, mode, 0).await;
        assert!(api::load_instance(&host, SID).await.unwrap().unwrap().awake);
        host.session_log.assert_rows(&[]);
        assert!(lifecycle(&host).is_empty());
    }
}

#[tokio::test]
async fn overlapping_stops_from_one_stale_read_commit_and_notify_once() {
    let (host, gate, name) = configured().await;
    host.mock_incus_instance(&name, "Running");
    ensure(&host, &gate, SID).await;
    state_wait(&host, json!({ "status_code": 200, "err": "" }));
    let stale = api::load_instance(&host, SID).await.unwrap().unwrap();
    let mut other_generation = stale.clone();
    other_generation.created_at = NEXT_CREATION.to_owned();

    let skipped =
        compute::stop_awake(&host, &gate, &other_generation, Activity::Stopped, false);
    assert!(skipped.await.is_none());
    assert!(api::load_instance(&host, SID).await.unwrap().unwrap().awake);
    let (first, second) = (
        compute::stop_awake(&host, &gate, &stale, Activity::Stopped, false),
        compute::stop_awake(&host, &gate, &stale, Activity::StoppedIdle, false),
    );
    let (first, second) = tokio::join!(first, second);
    assert!(first.is_some_and(|saved| saved.is_ok()));
    assert!(second.is_none());
    assert!(!api::load_instance(&host, SID).await.unwrap().unwrap().awake);
    host.session_log.assert_rows(&["Box stopped"]);
    assert_eq!(lifecycle(&host), [change("stopped")]);
    let stops = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "PUT")
        .count();
    assert_eq!(stops, 1);
}
