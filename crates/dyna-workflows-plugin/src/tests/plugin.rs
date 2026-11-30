use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dyna_workflows_core::{StepKind, StepState, WorkflowState, WorkflowStepRecord};
use serde_json::{Value, json};

use crate::api::{self, CallMeta, caller_policy};
use crate::engine::{RespHoldBrief, RespTransferredEvent, SessionClosedEvent, WorkflowEngine};
use crate::host::Host;
use crate::manifest::{
    ID, LINK_PLUGIN_ID, RESP_SERVICE, ROOMS_PLUGIN_ID, ROOMS_SERVICE, SERVICE, SUBS_PLUGIN_ID,
};
use crate::store;
use crate::tests::MockHost;
use crate::workers::TurnSettledEvent;

pub(super) async fn call_api(
    engine: &Arc<WorkflowEngine>,
    host: &Arc<MockHost>,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, String> {
    let host_dyn: Arc<dyn Host> = Arc::clone(host) as Arc<dyn Host>;
    let meta = CallMeta {
        caller,
        service: SERVICE,
        method,
    };
    api::dispatch(engine, host_dyn, meta, input)
        .await
        .map_err(|e| format!("{}: {}", e.code, e.message))
}

fn settled_ok(session_id: &str, turn_id: &str, text: String) -> TurnSettledEvent {
    TurnSettledEvent {
        room_id: "room_1".to_owned(),
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        outcome: "completed".to_owned(),
        final_text: text,
        error: String::new(),
        usage: Default::default(),
    }
}

fn done_step(key: &str, kind: StepKind, result: &str) -> WorkflowStepRecord {
    WorkflowStepRecord {
        key: key.to_owned(),
        parent: String::new(),
        kind,
        name: key.to_owned(),
        phase: String::new(),
        lane: String::new(),
        profile: "neon".to_owned(),
        detail: String::new(),
        version: 1,
        state: StepState::Done,
        worker_session_id: String::new(),
        result: result.to_owned(),
        reason: String::new(),
        raw_text: String::new(),
        tool_calls: 0,
        usage: Default::default(),
        started_at_ms: 1,
        ended_at_ms: Some(2),
        last_activity_ms: Some(2),
    }
}

pub(super) async fn wait_for_run_state(
    engine: &Arc<WorkflowEngine>,
    host: &Arc<MockHost>,
    run_id: &str,
    expected: &str,
) -> Value {
    for _ in 0..80 {
        let res = call_api(engine, host, Some("dyna.owner"), "status", json!({ "run_id": run_id }))
            .await
            .unwrap();
        if res["run"]["state"].as_str() == Some(expected) {
            return res;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for run {run_id} to reach state {expected}");
}

async fn wait_for_counter(counter: &AtomicUsize, target: usize) {
    for _ in 0..40 {
        if counter.load(Ordering::Relaxed) >= target {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn run_completes_agent_step_and_manages_hold() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let engine_hook = Arc::clone(&engine);
    let host_hook = Arc::clone(&host);
    host.set_worker_hook(move |worker_id, brief| {
        let eng = Arc::clone(&engine_hook);
        let h = Arc::clone(&host_hook);
        let wid = worker_id.to_owned();
        let text = format!("done:{brief}");
        tokio::spawn(async move {
            eng.on_session_turn_settled(&*h, settled_ok(&wid, "t1", text))
                .await;
        });
    });
    let script = r#"
export const meta = { name: "build", profiles: ["neon"] };
const a = await agent("check code", { name: "checker" });
return { a };
"#;
    let started = call_api(
        &engine,
        &host,
        Some("dyna.rooms"),
        "run",
        json!({ "room_id": "room_1", "actor_session": "ses_root", "script": script }),
    )
    .await
    .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    let status = wait_for_run_state(&engine, &host, &run_id, "done").await;
    let parsed: Value = serde_json::from_str(status["run"]["result"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["a"], "done:check code");
    assert!(!host.calls_to(RESP_SERVICE, "hold").is_empty());
    assert!(!host.calls_to(RESP_SERVICE, "release").is_empty());
}

#[tokio::test]
async fn schema_validation_nudges_up_to_three_turns_and_captures_raw_text() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let engine_hook = Arc::clone(&engine);
    let host_hook = Arc::clone(&host);
    host.set_worker_hook(move |worker_id, _| {
        let eng = Arc::clone(&engine_hook);
        let h = Arc::clone(&host_hook);
        let wid = worker_id.to_owned();
        tokio::spawn(async move {
            for turn in 1..=3 {
                eng.on_session_turn_settled(
                    &*h,
                    settled_ok(&wid, &format!("t{turn}"), "not-json-at-all".to_owned()),
                )
                .await;
            }
        });
    });
    let script = r#"
export const meta = { name: "strict", profiles: ["neon"] };
return await agent("return json", { schema: { type: "object", required: ["ok"] } });
"#;
    let started = call_api(
        &engine,
        &host,
        Some("dyna.owner"),
        "run",
        json!({ "room_id": "room_1", "script": script }),
    )
    .await
    .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    let status = wait_for_run_state(&engine, &host, &run_id, "failed").await;
    let step_key = status["steps"][0]["key"].as_str().unwrap();
    let full = call_api(
        &engine,
        &host,
        Some("dyna.owner"),
        "step",
        json!({ "run_id": run_id, "step_key": step_key }),
    )
    .await
    .unwrap();
    assert_eq!(full["step"]["raw_text"], "not-json-at-all");
    let notices = host.calls_to(ROOMS_SERVICE, "post_notice");
    let nudges = notices
        .iter()
        .filter(|n| n["text"].as_str().unwrap_or("").contains("valid JSON"))
        .count();
    assert!(nudges >= 2);
}

#[tokio::test]
async fn restart_recovery_replays_done_steps_with_zero_duplicate_worker_calls() {
    let host = MockHost::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let engine1 = Arc::new(WorkflowEngine::new());
    let (s1, e1, h1) = (Arc::clone(&starts), Arc::clone(&engine1), Arc::clone(&host));
    host.set_worker_hook(move |worker_id, brief| {
        s1.fetch_add(1, Ordering::Relaxed);
        if brief == "step-one" {
            let (eng, h, wid) = (Arc::clone(&e1), Arc::clone(&h1), worker_id.to_owned());
            tokio::spawn(async move {
                eng.on_session_turn_settled(&*h, settled_ok(&wid, "t1", "first-ok".to_owned()))
                    .await;
            });
        }
    });
    let script = "export const meta = { name: 'durable', profiles: ['neon'] };\nconst a = await agent('step-one'); const b = await agent('step-two'); return { a, b };";
    let started = call_api(
        &engine1,
        &host,
        Some("dyna.owner"),
        "run",
        json!({ "room_id": "room_1", "script": script }),
    )
    .await
    .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    wait_for_counter(&starts, 2).await;
    engine1.cancel_all();
    host.advance_ms(dyna_workflows_core::LEASE_MS + 1);
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    for s in store::list_run_steps(&*host_dyn, &run_id).await.unwrap() {
        if s.state == StepState::Running && !s.worker_session_id.is_empty() {
            let _ = crate::integrations::close_session(&*host_dyn, "room_1", &s.worker_session_id).await;
        }
    }
    let engine2 = Arc::new(WorkflowEngine::new());
    let (s2, e2, h2) = (Arc::clone(&starts), Arc::clone(&engine2), Arc::clone(&host));
    host.set_worker_hook(move |worker_id, brief| {
        s2.fetch_add(1, Ordering::Relaxed);
        let (eng, h, wid) = (Arc::clone(&e2), Arc::clone(&h2), worker_id.to_owned());
        let text = format!("recovered:{brief}");
        tokio::spawn(async move {
            eng.on_session_turn_settled(&*h, settled_ok(&wid, "t2", text))
                .await;
        });
    });
    engine2.mount_recovery(Arc::clone(&host_dyn)).await;
    let status = wait_for_run_state(&engine2, &host, &run_id, "done").await;
    let parsed: Value = serde_json::from_str(status["run"]["result"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["a"], "first-ok");
    assert_eq!(parsed["b"], "recovered:step-two");
    assert_eq!(starts.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn live_reload_joins_running_worker_and_refuses_ended_run() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let wid_box: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let (s_c, w_c) = (Arc::clone(&starts), Arc::clone(&wid_box));
    host.set_worker_hook(move |worker_id, _| {
        s_c.fetch_add(1, Ordering::Relaxed);
        *w_c.lock().unwrap() = Some(worker_id.to_owned());
    });
    let v1 = "export const meta = { name: 'rel', profiles: ['neon'] };\nconst a = await agent('shared', { name: 'w1' }); return { v: 1, a };";
    let v2 = "export const meta = { name: 'rel', profiles: ['neon'] };\nconst a = await agent('shared', { name: 'w1' }); return { v: 2, a };";
    let started = call_api(&engine, &host, Some("dyna.owner"), "run", json!({ "room_id": "room_1", "script": v1 }))
        .await
        .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    wait_for_counter(&starts, 1).await;
    let reloaded = call_api(&engine, &host, Some("dyna.owner"), "reload", json!({ "run_id": run_id, "script": v2 }))
        .await
        .unwrap();
    assert_eq!(reloaded["run"]["version"], 2);
    tokio::time::sleep(Duration::from_millis(40)).await;
    let wid = wid_box.lock().unwrap().clone().unwrap();
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    engine
        .on_session_turn_settled(&*host_dyn, settled_ok(&wid, "t1", "joined".to_owned()))
        .await;
    let status = wait_for_run_state(&engine, &host, &run_id, "done").await;
    let parsed: Value = serde_json::from_str(status["run"]["result"].as_str().unwrap()).unwrap();
    assert_eq!(parsed, json!({ "v": 2, "a": "joined" }));
    assert_eq!(starts.load(Ordering::Relaxed), 1);
    let err = call_api(&engine, &host, Some("dyna.owner"), "reload", json!({ "run_id": run_id, "script": v2 }))
        .await
        .unwrap_err();
    assert!(err.starts_with("run_ended:"));
}

#[tokio::test]
async fn resume_copies_done_steps_excluding_workflow_and_preserves_commit() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let prev = dyna_workflows_core::WorkflowRunRecord {
        id: "wf_prev".to_owned(),
        room_id: "room_1".to_owned(),
        session_id: "ses_prev".to_owned(),
        name: "resumable".to_owned(),
        repo: "org/repo".to_owned(),
        commit_sha: "abc1234".to_owned(),
        state: WorkflowState::Failed,
        version: 1,
        ..Default::default()
    };
    store::create_run(&*host_dyn, &prev, 0).await.unwrap();
    store::put_step(&*host_dyn, "wf_prev", &done_step("done_agent", StepKind::Agent, "\"ok\""))
        .await
        .unwrap();
    store::put_step(&*host_dyn, "wf_prev", &done_step("done_subwf", StepKind::Workflow, "\"sub\""))
        .await
        .unwrap();
    let script = "export const meta = { name: 'resumable', repo: 'org/repo', profiles: ['neon'] };\nreturn 42;";
    let resumed = call_api(
        &engine,
        &host,
        Some("dyna.owner"),
        "run",
        json!({ "room_id": "room_1", "script": script, "resume_of": "wf_prev" }),
    )
    .await
    .unwrap();
    let new_id = resumed["run"]["id"].as_str().unwrap().to_owned();
    assert_eq!(resumed["run"]["commit_sha"], "abc1234");
    assert!(store::get_step(&*host_dyn, &new_id, "done_agent").await.unwrap().is_some());
    assert!(store::get_step(&*host_dyn, &new_id, "done_subwf").await.unwrap().is_none());
}

#[tokio::test]
async fn deliver_post_verifies_handler_owner_and_steers_running_workers() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let ready = Arc::new(AtomicUsize::new(0));
    let r_c = Arc::clone(&ready);
    host.set_worker_hook(move |_, _| {
        r_c.fetch_add(1, Ordering::Relaxed);
    });
    let script = "export const meta = { name: 'steerable', profiles: ['neon'] };\nreturn await agent('wait', { name: 'w1' });";
    let started = call_api(&engine, &host, Some("dyna.owner"), "run", json!({ "room_id": "room_1", "script": script }))
        .await
        .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    let run_session = started["run"]["session_id"].as_str().unwrap().to_owned();
    wait_for_counter(&ready, 1).await;
    let bad = call_api(
        &engine,
        &host,
        Some(ROOMS_PLUGIN_ID),
        "deliver_post",
        json!({ "room_id": "room_1", "session_id": run_session, "text": "hi", "handler_owner": "dyna.other" }),
    )
    .await
    .unwrap_err();
    assert!(bad.starts_with("forbidden:"));
    let ok = call_api(
        &engine,
        &host,
        Some(ROOMS_PLUGIN_ID),
        "deliver_post",
        json!({ "room_id": "room_1", "session_id": run_session, "text": "steer", "handler_owner": ID }),
    )
    .await
    .unwrap();
    assert_eq!(ok["delivered"], true);
    let paused = call_api(&engine, &host, Some("dyna.owner"), "pause", json!({ "run_id": run_id }))
        .await
        .unwrap();
    assert_eq!(paused["paused"], true);
    assert!(!host.calls_to(ROOMS_SERVICE, "set_session_paused").is_empty());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    engine
        .on_session_closed(&*host_dyn, SessionClosedEvent { room_id: "room_1".to_owned(), closed: vec![run_session] })
        .await;
    let stopped = call_api(&engine, &host, Some("dyna.owner"), "status", json!({ "run_id": run_id }))
        .await
        .unwrap();
    assert_eq!(stopped["run"]["state"], "stopped");
}

#[tokio::test]
async fn service_subscription_event_checks_owner_and_handles_serve_and_state() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let script = "export const meta = { name: 'svc', profiles: ['neon'] };\nserve(async (ev, k, st) => { const p = (await st.get()) ?? 0; await st.set(p + ev.n); });";
    let started = call_api(
        &engine,
        &host,
        Some("dyna.owner"),
        "run",
        json!({ "room_id": "room_1", "script": script, "subscription_id": "sub_1" }),
    )
    .await
    .unwrap();
    let run_id = started["run"]["id"].as_str().unwrap().to_owned();
    wait_for_service_ready(&engine, &host, &run_id).await;
    let bad = call_api(
        &engine,
        &host,
        Some(SUBS_PLUGIN_ID),
        "on_subscription_event",
        json!({ "subscription_id": "sub_1", "room_id": "room_1", "key": "pr-1", "event": { "n": 5 }, "deliver_owner": "dyna.other" }),
    )
    .await
    .unwrap_err();
    assert!(bad.starts_with("forbidden:"));
    call_api(
        &engine,
        &host,
        Some(SUBS_PLUGIN_ID),
        "on_subscription_event",
        json!({ "subscription_id": "sub_1", "room_id": "room_1", "key": "pr-1", "event": { "n": 5 }, "deliver_owner": ID }),
    )
    .await
    .unwrap();
    wait_for_service_handled(&engine, &host, &run_id, 1).await;
    call_api(
        &engine,
        &host,
        Some(SUBS_PLUGIN_ID),
        "on_subscription_lifecycle",
        json!({ "subscription_id": "sub_1", "room_id": "room_1", "action": "remove", "enabled": false, "deliver_owner": ID }),
    )
    .await
    .unwrap();
    let ended = call_api(&engine, &host, Some("dyna.owner"), "status", json!({ "run_id": run_id }))
        .await
        .unwrap();
    assert_eq!(ended["run"]["state"], "stopped");
}

pub(super) async fn wait_for_service_ready(
    engine: &Arc<WorkflowEngine>,
    host: &Arc<MockHost>,
    run_id: &str,
) {
    for _ in 0..40 {
        let st = call_api(
            engine,
            host,
            Some("dyna.owner"),
            "status",
            json!({ "run_id": run_id }),
        )
        .await
        .unwrap();
        if st["run"]["served"]["state"] == "serving" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_service_handled(
    engine: &Arc<WorkflowEngine>,
    host: &Arc<MockHost>,
    run_id: &str,
    expected: u64,
) {
    for _ in 0..50 {
        let st = call_api(engine, host, Some("dyna.owner"), "status", json!({ "run_id": run_id }))
            .await
            .unwrap();
        if st["run"]["served"]["handled"].as_u64() == Some(expected) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {expected} handled events");
}

#[tokio::test]
async fn responsibilities_transferred_updates_run_starter() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let rec = dyna_workflows_core::WorkflowRunRecord {
        id: "wf_x".to_owned(),
        room_id: "room_1".to_owned(),
        session_id: "ses_wf".to_owned(),
        starter: "ses_child".to_owned(),
        name: "xfer".to_owned(),
        state: WorkflowState::Running,
        version: 1,
        ..Default::default()
    };
    store::create_run(&*host_dyn, &rec, 0).await.unwrap();
    engine
        .on_responsibilities_transferred(
            &*host_dyn,
            RespTransferredEvent {
                to_session_id: "ses_root".to_owned(),
                holds: vec![RespHoldBrief {
                    kind: "workflow".to_owned(),
                    id: "wf_x".to_owned(),
                }],
            },
        )
        .await;
    let updated = store::get_run(&*host_dyn, "wf_x").await.unwrap().unwrap();
    assert_eq!(updated.starter, "ses_root");
}

#[tokio::test]
async fn caller_policy_fails_closed_and_link_workflow_prevents_spoofing() {
    let policy = caller_policy();
    for method in [
        "run",
        "status",
        "step",
        "list",
        "reload",
        "steer",
        "pause",
        "unpause",
        "settings_get",
        "settings_set",
        "deliver_post",
        "on_subscription_event",
        "on_subscription_lifecycle",
        "link_workflow",
    ] {
        assert!(policy.check(None, method).is_err(), "{method} must reject None");
        assert!(
            policy.check(Some("dyna.untrusted"), method).is_err(),
            "{method} must reject untrusted caller"
        );
    }
    assert!(policy.check(Some("dyna.owner"), "deliver_post").is_err());
    assert!(policy.check(Some(ROOMS_PLUGIN_ID), "deliver_post").is_ok());
    assert!(policy.check(Some("dyna.owner"), "on_subscription_event").is_err());
    assert!(policy.check(Some(SUBS_PLUGIN_ID), "on_subscription_event").is_ok());
    assert!(policy.check(Some("dyna.owner"), "link_workflow").is_err());
    assert!(policy.check(Some(LINK_PLUGIN_ID), "link_workflow").is_ok());

    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    host.add_session("ses_worker", "worker", Some("ses_root"), true);
    let err = call_api(
        &engine,
        &host,
        Some(LINK_PLUGIN_ID),
        "link_workflow",
        json!({
            "room_id": "room_1",
            "session_id": "ses_worker",
            "payload": {
                "action": "run",
                "room_id": "room_spoofed",
                "actor_session": "ses_root",
                "script": "export const meta = { name: 's', profiles: ['neon'] };\nreturn 1;"
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("forbidden:"));
}

#[tokio::test]
async fn link_workflow_rejects_cross_room_status_and_step() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let rec = dyna_workflows_core::WorkflowRunRecord {
        id: "wf_secret".to_owned(),
        room_id: "room_a".to_owned(),
        session_id: "ses_a".to_owned(),
        name: "secret".to_owned(),
        state: WorkflowState::Done,
        version: 1,
        ..Default::default()
    };
    store::create_run(&*host_dyn, &rec, 0).await.unwrap();
    store::put_step(&*host_dyn, "wf_secret", &done_step("k1", StepKind::Agent, "\"x\""))
        .await
        .unwrap();
    let st_err = call_api(
        &engine,
        &host,
        Some(LINK_PLUGIN_ID),
        "link_workflow",
        json!({
            "room_id": "room_b",
            "session_id": "ses_root",
            "payload": { "action": "status", "run_id": "wf_secret" }
        }),
    )
    .await
    .unwrap_err();
    assert!(st_err.starts_with("forbidden:"));
    let step_err = call_api(
        &engine,
        &host,
        Some(LINK_PLUGIN_ID),
        "link_workflow",
        json!({
            "room_id": "room_b",
            "session_id": "ses_root",
            "payload": { "action": "step", "run_id": "wf_secret", "step_key": "k1" }
        }),
    )
    .await
    .unwrap_err();
    assert!(step_err.starts_with("forbidden:"));
}

#[tokio::test]
async fn run_merge_and_nested_workflow_ops_fail_as_unsupported() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    for (name, call) in [
        ("r", r#"await run("echo hi")"#),
        ("m", r#"await merge()"#),
        ("w", r#"await workflow("x", {})"#),
    ] {
        let script = format!(
            "export const meta = {{ name: '{name}', profiles: ['neon'] }};\nreturn {call};"
        );
        let started = call_api(
            &engine,
            &host,
            Some("dyna.owner"),
            "run",
            json!({ "room_id": "room_1", "script": script }),
        )
        .await
        .unwrap();
        let run_id = started["run"]["id"].as_str().unwrap().to_owned();
        let status = wait_for_run_state(&engine, &host, &run_id, "failed").await;
        let error = status["run"]["error"].as_str().unwrap();
        assert!(
            error.contains("not supported yet: needs a workspace-bound exec primitive"),
            "{name}: {error}"
        );
    }
}

fn running_run(id: &str, session_id: &str, started_at_ms: i64) -> dyna_workflows_core::WorkflowRunRecord {
    dyna_workflows_core::WorkflowRunRecord {
        id: id.to_owned(),
        room_id: "room_1".to_owned(),
        session_id: session_id.to_owned(),
        name: id.to_owned(),
        state: WorkflowState::Running,
        version: 1,
        started_at_ms,
        ..Default::default()
    }
}

#[tokio::test]
async fn create_run_enforces_the_running_limit_under_the_lock() {
    let host = MockHost::new();
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    store::create_run(&*host_dyn, &running_run("wf_a", "", 1), 1).await.unwrap();

    let err = store::create_run(&*host_dyn, &running_run("wf_b", "", 2), 1)
        .await
        .unwrap_err();

    assert_eq!(err.code, "limit_reached");
    assert!(store::get_run(&*host_dyn, "wf_b").await.unwrap().is_none());
}

#[tokio::test]
async fn reconcile_rebuilds_indexes_fails_sessionless_runs_and_drops_orphan_bindings() {
    let host = MockHost::new();
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    store::create_run(&*host_dyn, &running_run("wf_old", "ses_old", 1), 0).await.unwrap();
    store::create_run(&*host_dyn, &running_run("wf_new", "ses_new", 2), 0).await.unwrap();
    store::create_run(&*host_dyn, &running_run("wf_none", "", 3), 0).await.unwrap();
    {
        let mut kv = host.kv.lock().unwrap();
        kv.retain(|(ns, _), _| ns != store::NS_INDEX);
    }
    store::put_worker_binding(
        &*host_dyn,
        "ses_worker",
        &store::WorkerBinding {
            run_id: "wf_old".to_owned(),
            step_key: "gone".to_owned(),
            room_id: "room_1".to_owned(),
        },
    )
    .await
    .unwrap();

    store::reconcile_runs(&*host_dyn).await.unwrap();

    let ids = store::list_room_run_ids(&*host_dyn, "room_1").await.unwrap();
    assert_eq!(ids, ["wf_none", "wf_new", "wf_old"]);
    assert_eq!(store::list_indexed_rooms(&*host_dyn).await.unwrap(), ["room_1"]);
    let by_session = store::get_run_by_session(&*host_dyn, "ses_new").await.unwrap();
    assert_eq!(by_session.as_deref(), Some("wf_new"));
    let none = store::get_run(&*host_dyn, "wf_none").await.unwrap().unwrap();
    assert_eq!(none.state, WorkflowState::Failed);
    assert!(store::get_worker_binding(&*host_dyn, "ses_worker").await.unwrap().is_none());
}

#[tokio::test]
async fn reconcile_skips_an_undecodable_run_and_logs_its_key() {
    let host = MockHost::new();
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    store::create_run(&*host_dyn, &running_run("wf_ok", "ses_ok", 1), 0).await.unwrap();
    host.kv
        .lock()
        .unwrap()
        .insert((store::NS_RUNS.to_owned(), "run:wf_bad".to_owned()), json!("garbage"));

    let runs = store::reconcile_runs(&*host_dyn).await.unwrap();

    assert_eq!(runs.len(), 1);
    assert!(host.logs.lock().unwrap().iter().any(|m| m.contains("run:wf_bad")));
}

#[tokio::test]
async fn stop_run_leaves_a_finished_run_as_it_ended() {
    let host = MockHost::new();
    let engine = Arc::new(WorkflowEngine::new());
    let host_dyn: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
    let mut run = running_run("wf_done", "ses_done", 1);
    run.state = WorkflowState::Done;
    store::create_run(&*host_dyn, &run, 0).await.unwrap();

    engine.stop_run(&*host_dyn, "wf_done", true).await.unwrap();

    let after = store::get_run(&*host_dyn, "wf_done").await.unwrap().unwrap();
    assert_eq!(after.state, WorkflowState::Done);
}
