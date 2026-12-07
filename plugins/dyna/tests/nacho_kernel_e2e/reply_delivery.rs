use std::sync::Arc;
use std::time::Duration;

use dyna_ops::OpListRes;
use dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
use dyna_session_contracts::{DeliverReq, DeliverRes, METHOD_DELIVER, SESSION_INBOX};
use nacho_contracts::llm::{ToolCall, ToolDef};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolRes, RegisterToolReq};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{
    TestWorkflowsPlugin, create_approval_room_ids, invoke_session_tool, list_resp_holds,
    mount_ops_kernel, mount_rooms_kernel, owner_ops_call, start_session_id,
};
use crate::support::{
    MockCodeModePlugin, MockLlmPlugin, SERVICE_ROOMS, call_json, create_room_ids,
};

const START_HELPER_ARGS: &str = r#"{"action":"start","name":"helper","profile":"mock"}"#;

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

struct BarrierToolPlugin {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl PluginInstance for BarrierToolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.barrier".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_barrier".to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_barrier")?;
            let req = RegisterToolReq {
                plugin_id: "test.barrier".to_owned(),
                service: "service.test_barrier".to_owned(),
                def: ToolDef {
                    name: "wait_barrier".to_owned(),
                    description: "test barrier".to_owned(),
                    parameters: json!({"type": "object", "properties": {}}),
                },
            };
            let _ = ctx
                .call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        _method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let released = release.notified();
            entered.notify_one();
            released.await;
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: "released".to_owned(),
                output: "released".to_owned(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
                run_id: None,
                images: Vec::new(),
            })
        })
    }
}

struct OpsHarness {
    kernel: Kernel,
    llm: Arc<MockLlmPlugin>,
    observer: Arc<TestWorkflowsPlugin>,
    room_id: String,
    root_id: String,
    worker_id: String,
}

async fn setup_ops_harness() -> Result<OpsHarness, KernelError> {
    let llm = Arc::new(MockLlmPlugin::default());
    let kernel = mount_ops_kernel(llm.clone(), Arc::new(MockCodeModePlugin::default())).await?;
    let observer = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel
        .register_plugin(observer.clone(), Payload::empty())
        .await?;
    let (room_id, root_id) = create_approval_room_ids(&kernel).await?;
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await?;
    Ok(OpsHarness {
        kernel,
        llm,
        observer,
        room_id,
        root_id,
        worker_id,
    })
}

async fn clear_last_turn_end(kernel: &Kernel, session: &str) -> Result<(), KernelError> {
    let location = json!({"namespace": "dyna_rooms_sess", "key": format!("sess:{session}")});
    let record: Value = call_json(kernel, services::STORAGE, "kv_get", location.clone()).await?;
    let mut put = location;
    put["value"] = record["value"].clone();
    assert!(put["value"].is_object());
    put["value"]["last_turn_ended_ms"] = json!(0);
    let _: Value = call_json(kernel, services::STORAGE, "kv_put", put).await?;
    Ok(())
}

async fn set_paused(
    kernel: &Kernel,
    room_id: &str,
    session_id: &str,
    paused: bool,
) -> Result<(), KernelError> {
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "set_session_paused",
        json!({"room_id": room_id, "session_id": session_id, "paused": paused}),
    )
    .await?;
    Ok(())
}

async fn wait_for_settled_nth(
    observer: &TestWorkflowsPlugin,
    idx: usize,
) -> Result<Value, KernelError> {
    for _ in 0..50 {
        let found = observer
            .session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(t, _)| t == TOPIC_SESSION_TURN_SETTLED)
            .nth(idx)
            .map(|(_, val)| val.clone());
        if let Some(val) = found {
            return Ok(val);
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(50),
            observer.event_notify.notified(),
        )
        .await;
    }
    Err(KernelError::plugin("timeout", format!("missing settled event {idx}")))
}

async fn job_hold_count(kernel: &Kernel, session_id: &str) -> Result<usize, KernelError> {
    let holds = list_resp_holds(kernel, session_id).await?;
    Ok(holds.holds.iter().filter(|h| h.kind == "job").count())
}

async fn read_feed(kernel: &Kernel, room_id: &str) -> Result<Vec<Value>, KernelError> {
    call_json(kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": room_id})).await
}

fn assert_no_stranded_notice(feed: &[Value]) {
    assert!(!feed.iter().any(|e| {
        e["post"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("What you were waiting for is gone"))
    }));
}

async fn start_blocked_worker_op(h: &OpsHarness) -> Result<String, KernelError> {
    set_paused(&h.kernel, &h.room_id, &h.root_id, true).await?;
    h.llm.push(
        "",
        vec![ToolCall {
            id: "c1".to_owned(),
            name: "session".to_owned(),
            arguments: START_HELPER_ARGS.to_owned(),
        }],
    );
    h.llm.push("waiting for op approval", Vec::new());
    let post_res = invoke_session_tool(
        &h.kernel,
        &h.root_id,
        "post",
        json!({"text": "start helper", "mentions": ["@worker"]}),
    )
    .await?;
    assert!(post_res.ok);
    let w1 = wait_for_settled_nth(&h.observer, 0).await?;
    assert_eq!(w1["session_id"], h.worker_id);
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await?, 1);
    let ops: OpListRes = owner_ops_call(&h.kernel, "op_list", json!({"room_id": &h.room_id})).await?;
    assert_eq!(ops.operations.len(), 1);
    Ok(ops.operations[0].id.clone())
}

#[tokio::test]
async fn engine_notice_without_an_owed_reply_explains_why_final_text_is_not_posted() {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("The build needs a fix.", Vec::new());
    let (kernel, _) = mount_rooms_kernel(llm.clone(), Arc::new(MockCodeModePlugin::default()))
        .await
        .unwrap();
    let observer = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel
        .register_plugin(observer.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let delivered: DeliverRes = call_json(
        &kernel,
        SESSION_INBOX,
        METHOD_DELIVER,
        json!(DeliverReq {
            session_id: root_id,
            text: "CI failed".to_owned(),
            kind: "github".to_owned(),
            wake: true,
            ..DeliverReq::default()
        }),
    )
    .await
    .unwrap();
    assert!(delivered.woke);

    let settled = observer.wait_for_settled().await.unwrap();
    assert_eq!(settled["final_text"], "The build needs a fix.");
    assert!(llm.recorded()[0].messages.iter().any(|message| {
        message.content == concat!(
            "[Dyna] From the Dyna engine, as a system notice. This input has no automatic reply. ",
            "Use `post` if someone is waiting for a result from it.\n\n",
            "CI failed"
        )
    }));
    let feed = read_feed(&kernel, &room_id).await.unwrap();
    assert!(feed.iter().any(|entry| entry["post"]["text"] == "CI failed"));
    assert!(!feed.iter().any(|entry| entry["post"]["text"] == "The build needs a fix."));
}

#[tokio::test]
async fn op_approval_after_requesting_turn_settles() {
    let h = setup_ops_harness().await.unwrap();
    let op_id = start_blocked_worker_op(&h).await.unwrap();
    let feed_wait = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed_wait.iter().any(|e| {
        e["post"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("worker's turn ended; it is waiting for 1 job."))
    }));

    set_paused(&h.kernel, &h.room_id, &h.worker_id, true).await.unwrap();
    let _: Value = call_json(
        &h.kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({"room_id": &h.room_id, "text": "approve worker and report back"}),
    )
    .await
    .unwrap();
    h.llm.push(
        "",
        vec![ToolCall {
            id: "c2".to_owned(),
            name: "op".to_owned(),
            arguments: json!({"action": "decide", "id": op_id, "decision": "allow"}).to_string(),
        }],
    );
    h.llm.push("approved op, waiting on worker", Vec::new());
    set_paused(&h.kernel, &h.room_id, &h.root_id, false).await.unwrap();
    assert_eq!(wait_for_settled_nth(&h.observer, 1).await.unwrap()["session_id"], h.root_id);

    h.llm.push(
        "",
        vec![ToolCall {
            id: "c3".to_owned(),
            name: "session".to_owned(),
            arguments: START_HELPER_ARGS.to_owned(),
        }],
    );
    h.llm.push("helper created after approval", Vec::new());
    h.llm.push("worker finished creating helper", Vec::new());
    clear_last_turn_end(&h.kernel, &h.root_id).await.unwrap();
    set_paused(&h.kernel, &h.room_id, &h.worker_id, false).await.unwrap();

    assert_eq!(wait_for_settled_nth(&h.observer, 2).await.unwrap()["final_text"], "helper created after approval");
    assert_eq!(wait_for_settled_nth(&h.observer, 3).await.unwrap()["final_text"], "worker finished creating helper");
    let _ = h.kernel.emit("dyna.rooms.tick", Payload::empty()).await.unwrap();
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 0);
    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "helper created after approval"));
    assert!(feed.iter().any(|e| e["post"]["text"] == "worker finished creating helper"));
    assert_no_stranded_notice(&feed);
}

#[tokio::test]
async fn op_approval_before_requesting_turn_settles() {
    let h = setup_ops_harness().await.unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _ = h
        .kernel
        .register_plugin(
            Arc::new(BarrierToolPlugin {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    set_paused(&h.kernel, &h.room_id, &h.root_id, true).await.unwrap();

    h.llm.push("", vec![tool_call("c1", "session", START_HELPER_ARGS)]);
    h.llm.push("", vec![tool_call("c2", "wait_barrier", "{}")]);
    h.llm.push("", vec![tool_call("c3", "session", START_HELPER_ARGS)]);
    h.llm.push("helper created after mid-turn approval", Vec::new());

    let _ = invoke_session_tool(
        &h.kernel,
        &h.root_id,
        "post",
        json!({"text": "start helper", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    entered.notified().await;

    let ops: OpListRes = owner_ops_call(&h.kernel, "op_list", json!({"room_id": &h.room_id}))
        .await
        .unwrap();
    let _: Value = owner_ops_call(
        &h.kernel,
        "op_decide",
        json!({"id": &ops.operations[0].id, "decision": "allow"}),
    )
    .await
    .unwrap();
    release.notify_one();

    let w1 = wait_for_settled_nth(&h.observer, 0).await.unwrap();
    assert_eq!(w1["session_id"], h.worker_id);
    assert_eq!(w1["final_text"], "helper created after mid-turn approval");
    let _ = h.kernel.emit("dyna.rooms.tick", Payload::empty()).await.unwrap();
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 0);
    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "helper created after mid-turn approval"));
    assert_no_stranded_notice(&feed);
}

#[tokio::test]
async fn op_pending_with_interleaved_dm_still_replies_to_parent() {
    let h = setup_ops_harness().await.unwrap();
    let op_id = start_blocked_worker_op(&h).await.unwrap();

    h.llm.push("handled dm while waiting", Vec::new());
    let _: Value = call_json(
        &h.kernel,
        SERVICE_ROOMS,
        "owner_dm",
        json!({"room_id": &h.room_id, "session_id": &h.worker_id, "text": "status check"}),
    )
    .await
    .unwrap();
    assert_eq!(wait_for_settled_nth(&h.observer, 1).await.unwrap()["final_text"], "handled dm while waiting");
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 1);

    h.llm.push(
        "",
        vec![ToolCall {
            id: "c2".to_owned(),
            name: "session".to_owned(),
            arguments: START_HELPER_ARGS.to_owned(),
        }],
    );
    h.llm.push("helper done after dm", Vec::new());
    let _: Value = owner_ops_call(
        &h.kernel,
        "op_decide",
        json!({"id": op_id, "decision": "allow"}),
    )
    .await
    .unwrap();

    assert_eq!(wait_for_settled_nth(&h.observer, 2).await.unwrap()["final_text"], "helper done after dm");
    let _ = h.kernel.emit("dyna.rooms.tick", Payload::empty()).await.unwrap();
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 0);
    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "helper done after dm"));
    assert_no_stranded_notice(&feed);
}

#[tokio::test]
async fn op_deny_wakes_child_and_reports_to_parent() {
    let h = setup_ops_harness().await.unwrap();
    let op_id = start_blocked_worker_op(&h).await.unwrap();

    h.llm.push("op was denied by parent", Vec::new());
    let _: Value = owner_ops_call(
        &h.kernel,
        "op_decide",
        json!({"id": op_id, "decision": "deny", "reason": "not allowed"}),
    )
    .await
    .unwrap();

    assert_eq!(wait_for_settled_nth(&h.observer, 1).await.unwrap()["final_text"], "op was denied by parent");
    let _ = h.kernel.emit("dyna.rooms.tick", Payload::empty()).await.unwrap();
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 0);
    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "op was denied by parent"));
    assert_no_stranded_notice(&feed);
}

#[tokio::test]
async fn op_self_withdraw_releases_hold_and_settles_without_waiting() {
    let h = setup_ops_harness().await.unwrap();
    set_paused(&h.kernel, &h.room_id, &h.root_id, true).await.unwrap();
    let expected_op_id = format!("op_{}_1", h.room_id);

    h.llm.push(
        "",
        vec![ToolCall {
            id: "c1".to_owned(),
            name: "session".to_owned(),
            arguments: START_HELPER_ARGS.to_owned(),
        }],
    );
    h.llm.push(
        "",
        vec![ToolCall {
            id: "c2".to_owned(),
            name: "op".to_owned(),
            arguments: json!({"action": "withdraw", "id": expected_op_id}).to_string(),
        }],
    );
    h.llm.push("withdrew my own op", Vec::new());

    let _ = invoke_session_tool(
        &h.kernel,
        &h.root_id,
        "post",
        json!({"text": "start helper", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();

    assert_eq!(wait_for_settled_nth(&h.observer, 0).await.unwrap()["final_text"], "withdrew my own op");
    assert_eq!(job_hold_count(&h.kernel, &h.worker_id).await.unwrap(), 0);
    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "withdrew my own op"));
    assert!(!feed.iter().any(|e| {
        e["post"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("worker's turn ended; it is waiting"))
    }));
}

#[tokio::test]
async fn repeated_reconcile_ticks_do_not_duplicate_op_job_completion() {
    let h = setup_ops_harness().await.unwrap();
    let op_id = start_blocked_worker_op(&h).await.unwrap();
    set_paused(&h.kernel, &h.room_id, &h.worker_id, true).await.unwrap();

    let _: Value = owner_ops_call(
        &h.kernel,
        "op_decide",
        json!({"id": &op_id, "decision": "deny", "reason": "no"}),
    )
    .await
    .unwrap();
    let _ = h.kernel.emit("dyna.ops.tick", Payload::empty()).await.unwrap();
    let _ = h.kernel.emit("dyna.ops.tick", Payload::empty()).await.unwrap();

    let feed = read_feed(&h.kernel, &h.room_id).await.unwrap();
    let denied_count = feed
        .iter()
        .filter(|e| {
            e["post"]["text"]
                .as_str()
                .is_some_and(|t| t.contains(&op_id) && t.contains("denied"))
        })
        .count();
    assert_eq!(denied_count, 1);
}
