#![forbid(unsafe_code)]

#[path = "nacho_kernel_e2e/timer_saturation.rs"]
mod timer_saturation;
#[path = "nacho_kernel_e2e/quota_wait.rs"]
mod quota_wait;
#[path = "nacho_kernel_e2e/registry_authority.rs"]
mod registry_authority;
#[path = "nacho_kernel_e2e/reply_delivery.rs"]
mod reply_delivery;
#[path = "support/midturn_delivery.rs"]
mod midturn_delivery;
mod support;
#[path = "support/history.rs"]
mod history;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use dyna_goals::{DynaGoalsNativePlugin, GoalState, ListGoalsRes};
use dyna_ops::{
    DynaOpsNativePlugin, OpDecideRes, OpListRes, OpState, OpWithdrawRes,
    QuestionAnswerRes, QuestionListRes, SERVICE as SERVICE_OPS,
};
use dyna_responsibilities::{
    CheckinStatusRes, CheckinsConfig, DynaResponsibilitiesNativePlugin, ListRes,
    SERVICE as SERVICE_RESP, TOPIC_CHECKINS_TICK, TOPIC_TRANSFER, TransferHookPayload,
};
use dyna_rooms::{DynaRoomsNativePlugin, TOPIC_SESSION_STEP, TOPIC_SESSION_TURN_SETTLED};
use dyna_subscriptions::{
    AddRes as SubAddRes, DynaSubscriptionsNativePlugin, IngestFeedRes, ListRes as SubListRes,
    SERVICE as SERVICE_SUBS, TickRes,
};
use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::llm::ToolCall;
use nacho_contracts::{services, topics};
use nacho_contracts::timer::{
    CancelOwnerTimersReq, CancelOwnerTimersRes, CancelTimerReq, CancelTimerRes, ScheduleTimerReq,
    ScheduleTimerRes,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_durable_loop::DurableLoopNativePlugin;
use nacho_tools_core::ToolsCoreNativePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use session_log::SessionLogNativePlugin;
use tokio::sync::Notify;
use support::*;

async fn mount_rooms_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<DynaRoomsNativePlugin>), KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let _ = kernel
        .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    Ok((kernel, rooms))
}

#[derive(Default)]
struct TestSatellitePlugin {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestSatellitePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.test_satellite".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_satellite".to_owned()],
            requires: vec![SERVICE_RESP.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_satellite")?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "satellite not mounted"))?;
            if method == "checkins_status" {
                ctx.call_service(SERVICE_RESP, "checkin_status", input).await
            } else {
                ctx.call_service(SERVICE_RESP, method, input).await
            }
        })
    }
}

async fn mount_rooms_with_resp_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<DynaRoomsNativePlugin>), KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestSatellitePlugin::default()), Payload::empty())
        .await?;
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let _ = kernel
        .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    Ok((kernel, rooms))
}

struct TransferVetoPlugin {
    reason: String,
}

impl PluginInstance for TransferVetoPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.transfer-veto".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(TOPIC_TRANSFER, 0)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        let reason = self.reason.clone();
        Box::pin(async move {
            if topic != TOPIC_TRANSFER {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut hook: TransferHookPayload = data.parse_json()?;
            hook.veto = true;
            hook.reason = reason;
            Ok(InterceptOutcome::Halt(Payload::json(&hook)?))
        })
    }
}

async fn wait_for_feed_text(
    kernel: &Kernel,
    room_id: &str,
    needle: &str,
) -> Result<Vec<Value>, KernelError> {
    for _ in 0..200 {
        let entries: Vec<Value> = call_json(
            kernel,
            SERVICE_ROOMS,
            "read_feed",
            json!({"room_id": room_id}),
        )
        .await?;
        let found = entries.iter().any(|e| {
            e.get("post")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains(needle))
        });
        if found {
            return Ok(entries);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Err(KernelError::plugin(
        "timeout",
        format!("timed out waiting for feed text '{needle}'"),
    ))
}

async fn start_session_id(
    kernel: &Kernel,
    room_id: &str,
    name: &str,
    parent: &str,
    brief: &str,
) -> Result<String, KernelError> {
    let res: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_start_session",
        json!({"room_id": room_id, "name": name, "parent": parent, "profile": "mock", "brief": brief}),
    )
    .await?;
    res["session"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| KernelError::plugin("bad_response", "missing session.id"))
}

async fn invoke_session_tool(
    kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    call_json(
        kernel,
        SERVICE_ROOMS,
        "invoke_tool",
        json!(InvokeToolReq {
            session_id: session_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
            parent_call_id: None,
        }),
    )
    .await
}

#[tokio::test]
async fn e2e_room_tree_durable_loop_turn_and_parent_reply() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    let _worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "")
        .await
        .unwrap();

    llm.push("worker finished task", Vec::new());
    llm.push("lead got worker reply", Vec::new());

    let post_res = invoke_session_tool(
        &kernel,
        &lead_id,
        "post",
        json!({"text": "run task", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    assert!(post_res.ok);

    let feed = wait_for_feed_text(&kernel, &room_id, "worker finished task")
        .await
        .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "worker finished task"));
    assert!(!llm.recorded().is_empty());
}

#[tokio::test]
async fn e2e_mid_turn_steer_and_pre_model_live_context_diff() {
    let llm = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let codemode = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
        ..MockCodeModePlugin::default()
    });
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(Arc::clone(&llm), codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    llm.push(
        "running code",
        vec![ToolCall {
            id: "c1".to_owned(),
            name: "code_exec".to_owned(),
            arguments: r#"{"code":"echo hi"}"#.to_owned(),
        }],
    );
    llm.push("done after steer", Vec::new());

    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "initial task")
        .await
        .unwrap();
    entered.notified().await;
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({"room_id": &room_id, "text": "mid-turn steer", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_one();

    let _ = wait_for_feed_text(&kernel, &room_id, "done after steer")
        .await
        .unwrap();
    let reqs = llm.recorded();
    assert_eq!(reqs.len(), 2);
    let steer = "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nmid-turn steer";
    assert!(reqs[1].messages.iter().any(|m| m.role == "user" && m.content == steer));
    assert!(reqs[1].messages.iter().all(|m| m.role != "system"));

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker_id, "kind": "shell_job", "id": "job1", "label": "build"}),
    )
    .await
    .unwrap();
    let hook_req = Payload::json(&json!({"session_id": &worker_id, "turn_id": 2, "step": 0})).unwrap();
    let first: Value = kernel.emit(topics::AGENT_PRE_MODEL, hook_req.clone()).await.unwrap().parse_json().unwrap();
    assert!(first["messages"][0]["content"].as_str().unwrap().contains("build"));
    assert!(first.get("kv_ops").is_none());
    let replay: Value = kernel.emit(topics::AGENT_PRE_MODEL, hook_req).await.unwrap().parse_json().unwrap();
    assert_eq!(replay["messages"], first["messages"]);
    let next_req = Payload::json(&json!({"session_id": &worker_id, "turn_id": 2, "step": 1})).unwrap();
    let second: Value = kernel.emit(topics::AGENT_PRE_MODEL, next_req).await.unwrap().parse_json().unwrap();
    assert_eq!(second["messages"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn completed_compaction_reaches_the_room_feed_without_exposing_the_summary() {
    let llm = Arc::new(MockLlmPlugin::default());
    let (kernel, _) = mount_rooms_kernel(Arc::clone(&llm), Arc::default()).await.unwrap();
    let (room, session) = create_room_ids(&kernel).await.unwrap();
    let compact = || async {
        call_json::<nacho_contracts::agent::CompactRes>(
            &kernel, services::LOOP, "compact", json!({"session_id": session}),
        ).await.unwrap()
    };
    for prompt in ["early turn", &"oversized earlier turn ".repeat(3_200), "recent turn"] {
        llm.push("mock answer", Vec::new());
        let turn: TurnRes = call_json(&kernel, services::LOOP, "run_turn", json!({
            "session_id": session, "prompt": prompt, "model_config": mock_model_config(),
        })).await.unwrap();
        assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    }
    llm.push("synthetic private summary", Vec::new());
    assert!(compact().await.compacted);
    assert!(!compact().await.compacted);
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": room}))
        .await.unwrap();
    let notices: Vec<_> = feed.iter().filter(|entry| entry["from"]["kind"] == "engine").collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["post"]["text"], "root compacted its context.");
    assert!(notices[0].get("deliveries").is_none());
}

#[tokio::test]
async fn e2e_standalone_durable_loop_without_dyna_rooms() {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("standalone ok", Vec::new());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_base_kernel(llm, codemode).await.unwrap();

    let res: TurnRes = call_json(
        &kernel,
        services::LOOP,
        "run_turn",
        json!(RunTurnReq {
            session_id: "standalone_sess".to_owned(),
            prompt: "hi".to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            model_config: mock_model_config(),
            max_steps: 4,
            step_budget: None,
            supports_vision: Some(true),
            context_window: None,
            expected_runtime_id: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "standalone ok".to_owned()
        }
    );
}

async fn list_resp_holds(kernel: &Kernel, session_id: &str) -> Result<ListRes, KernelError> {
    call_json(kernel, SERVICE_RESP, "list", json!({"session_id": session_id})).await
}

#[tokio::test]
async fn e2e_responsibilities_child_hold_progress_and_hand_up_on_close() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(Arc::clone(&llm), codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    llm.push("worker done", Vec::new());
    llm.push("lead noted", Vec::new());
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "do work")
        .await
        .unwrap();

    let before = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert_eq!(before.holds.len(), 1);
    assert_eq!((before.holds[0].kind.as_str(), before.holds[0].id.as_str()), ("child", worker_id.as_str()));
    assert_eq!(before.holds[0].owner_plugin.as_str(), "dyna.rooms");
    let initial_progress = before.holds[0].last_progress_at_ms;

    let _ = wait_for_feed_text(&kernel, &room_id, "worker done").await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let after = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert!(after.holds[0].last_progress_at_ms >= initial_progress);

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker_id, "kind": "goal", "id": "g1", "label": "ship"}),
    )
    .await
    .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap();

    assert!(list_resp_holds(&kernel, &worker_id).await.unwrap().holds.is_empty());
    let final_holds = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert_eq!(final_holds.holds.len(), 1);
    assert_eq!((final_holds.holds[0].kind.as_str(), final_holds.holds[0].id.as_str()), ("goal", "g1"));
}

#[tokio::test]
async fn e2e_responsibilities_transfer_veto_blocks_close() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode)
        .await
        .unwrap();
    let veto = Arc::new(TransferVetoPlugin {
        reason: "goal requires owner signoff".to_owned(),
    });
    let _ = kernel.register_plugin(veto, Payload::empty()).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker_id, "kind": "goal", "id": "g9", "label": "blocked"}),
    )
    .await
    .unwrap();

    let err = call_json::<Value>(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("goal requires owner signoff"));

    let sessions: Value =
        call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
            .await
            .unwrap();
    let worker = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session"]["id"] == worker_id)
        .unwrap();
    assert_eq!(worker["session"]["state"], "open");
    let worker_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &worker_id}))
            .await
            .unwrap();
    assert_eq!(worker_holds.holds.len(), 1);
}

#[tokio::test]
async fn e2e_responsibilities_move_keeps_session_holds_and_moves_child_hold() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_a = start_session_id(&kernel, &room_id, "lead-a", &root_id, "")
        .await
        .unwrap();
    let lead_b = start_session_id(&kernel, &room_id, "lead-b", &root_id, "")
        .await
        .unwrap();
    let worker = start_session_id(&kernel, &room_id, "worker", &lead_a, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker, "kind": "pr", "id": "42", "label": "PR #42"}),
    )
    .await
    .unwrap();

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_move_session",
        json!({"room_id": &room_id, "session_id": &worker, "new_parent": &lead_b}),
    )
    .await
    .unwrap();

    let a_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &lead_a}))
            .await
            .unwrap();
    let b_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &lead_b}))
            .await
            .unwrap();
    let w_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &worker}))
            .await
            .unwrap();
    assert!(a_holds.holds.is_empty());
    assert_eq!(b_holds.holds.len(), 1);
    assert_eq!((b_holds.holds[0].kind.as_str(), b_holds.holds[0].id.as_str()), ("child", worker.as_str()));
    assert_eq!(w_holds.holds.len(), 1);
    assert_eq!((w_holds.holds[0].kind.as_str(), w_holds.holds[0].id.as_str()), ("pr", "42"));
}

#[tokio::test]
async fn e2e_rooms_operates_cleanly_without_responsibilities_plugin() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    let worker = start_session_id(&kernel, &room_id, "worker", &lead, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_move_session",
        json!({"room_id": &room_id, "session_id": &worker, "new_parent": &root_id}),
    )
    .await
    .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker}),
    )
    .await
    .unwrap();
    let hook_req = Payload::json(&json!({"session_id": &lead, "turn_id": 1, "step": 0})).unwrap();
    let res: Value = kernel
        .emit(topics::AGENT_PRE_MODEL, hook_req)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res["messages"][0]["content"].as_str().unwrap().contains("Contacts: you=lead"));
}

async fn mount_checkins_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
    cfg: CheckinsConfig,
) -> Result<Kernel, KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(TestTimerPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(
            Arc::new(DynaResponsibilitiesNativePlugin::new()),
            Payload::json(&cfg)?,
        )
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestSatellitePlugin::default()), Payload::empty())
        .await?;
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let _ = kernel
        .register_plugin(rooms as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    Ok(kernel)
}

async fn checkin_status(
    kernel: &Kernel,
    session_id: &str,
) -> Result<CheckinStatusRes, KernelError> {
    call_json(
        kernel,
        "service.test_satellite",
        "checkins_status",
        json!({"session_id": session_id}),
    )
    .await
}

#[tokio::test]
async fn e2e_checkins_stale_hold_checkin_parent_escalation_and_progress_reset() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let cfg = CheckinsConfig {
        stall_ms: 15,
        checkin_interval_ms: 15,
        escalate_ms: 20,
        tick_interval_ms: 60_000,
    };
    let kernel = mount_checkins_kernel(llm, codemode, cfg).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker_id, "kind": "goal", "id": "g1", "label": "ship"}),
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 1);

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 2);
    let feed: Vec<Value> =
        call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
            .await
            .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("Check-in:")));
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("Stall escalation:")));

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "progress",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &worker_id, "kind": "goal", "id": "g1"}),
    )
    .await
    .unwrap();
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 0);
}

#[tokio::test]
async fn e2e_checkins_root_escalation() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let cfg = CheckinsConfig {
        stall_ms: 15,
        checkin_interval_ms: 15,
        escalate_ms: 20,
        tick_interval_ms: 60_000,
    };
    let kernel = mount_checkins_kernel(llm, codemode, cfg).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"plugin_id": "dyna.test_satellite", "session_id": &root_id, "kind": "goal", "id": "g_root", "label": "lead"}),
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    let feed: Vec<Value> =
        call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
            .await
            .unwrap();
    assert!(feed.iter().any(|e| {
        e["post"]["text"].as_str().unwrap_or("").contains("Stall escalation:")
    }));
}

async fn mount_goals_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaGoalsNativePlugin::new()), Payload::empty())
        .await?;
    Ok(kernel)
}

async fn owner_goal_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_goals", method, input).await
}

#[tokio::test]
async fn e2e_goals_hold_progress_close_fold_and_done_release() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_goals_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "").await.unwrap();

    let _: Value = owner_goal_call(
        &kernel,
        "set",
        json!({"room_id": &room_id, "session": &lead_id, "text": "lead goal", "done_when": "shipped"}),
    )
    .await
    .unwrap();
    let _: Value = owner_goal_call(
        &kernel,
        "set",
        json!({"room_id": &room_id, "session": &worker_id, "text": "worker goal", "done_when": "green"}),
    )
    .await
    .unwrap();

    let before = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert_eq!(before.holds.len(), 1);
    let t0 = before.holds[0].last_progress_at_ms;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let _: Value = owner_goal_call(&kernel, "item", json!({"room_id": &room_id, "goal": "g2", "text": "write tests"}))
        .await
        .unwrap();
    let after = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert!(after.holds[0].last_progress_at_ms >= t0);

    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_close_session", json!({"room_id": &room_id, "session_id": &worker_id}))
        .await
        .unwrap();
    let all: ListGoalsRes = owner_goal_call(&kernel, "list", json!({"room_id": &room_id, "all": true}))
        .await
        .unwrap();
    let g1 = all.goals.iter().find(|g| g.id == "g1").unwrap();
    let g2 = all.goals.iter().find(|g| g.id == "g2").unwrap();
    assert_eq!((g2.state, g2.folded_goal.as_str()), (GoalState::Dropped, "g1"));
    assert_eq!(g1.items.len(), 2);
    assert_eq!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.len(), 1);

    let _: Value = owner_goal_call(&kernel, "done", json!({"room_id": &room_id, "goal": "g1", "summary": "wrapped", "drop": true}))
        .await
        .unwrap();
    assert!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.is_empty());
}

#[derive(Default)]
struct TestUiPlugin {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestUiPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.ui".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_ui_ops".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_ui_ops")?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "ui stub not mounted"))?;
            ctx.call_service(SERVICE_OPS, method, input).await
        })
    }
}

async fn invoke_via_tools(
    kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    call_json(
        kernel,
        services::TOOLS,
        "invoke",
        json!(InvokeToolReq {
            session_id: session_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
            parent_call_id: None,
        }),
    )
    .await
}

async fn create_approval_room_ids(kernel: &Kernel) -> Result<(String, String), KernelError> {
    let created: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({"name": "dyna-approval", "root_profile": "mock", "approval_required": true}),
    )
    .await?;
    let room_id = created["room"]["id"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing room.id"))?
        .to_owned();
    let root_id = created["root_session"]["id"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing root_session.id"))?
        .to_owned();
    Ok((room_id, root_id))
}

async fn owner_ops_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_ops", method, input).await
}

async fn mount_ops_kernel(
    llm: Arc<MockLlmPlugin>,
    _codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    let kernel = Kernel::new();
    let _ = kernel
        .register_plugin(Arc::new(MemoryStoragePlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(SessionLogNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel.register_plugin(llm, Payload::empty()).await?;
    let _ = kernel
        .register_plugin(Arc::new(ToolsCoreNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(MockComputePlugin), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(MockRuntimesPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(MockProfilesPlugin), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaRoomsNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestSatellitePlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaOpsNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestUiPlugin::default()), Payload::empty())
        .await?;
    Ok(kernel)
}

#[tokio::test]
async fn e2e_ops_approval_flow_decide_deny_and_withdraw() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();

    let start_args = json!({"action": "start", "name": "worker", "profile": "mock"});
    let pending = invoke_via_tools(&kernel, &lead_id, "session", start_args.clone())
        .await
        .unwrap();
    assert!(pending.ok && pending.summary.starts_with("requested ("), "{pending:?}");
    let ops: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    assert_eq!(ops.operations.len(), 1);
    assert_eq!(ops.operations[0].tool_name, "session");

    let approved: OpDecideRes = owner_ops_call(
        &kernel,
        "op_decide",
        json!({"id": &ops.operations[0].id, "decision": "allow"}),
    )
    .await
    .unwrap();
    assert_eq!(approved.operation.state, OpState::Approved);

    let retried = invoke_via_tools(&kernel, &lead_id, "session", start_args)
        .await
        .unwrap();
    assert!(retried.ok, "{}", retried.output);
    let sessions: Value = call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
        .await
        .unwrap();
    let created = sessions["sessions"].as_array().unwrap().iter().find(|s| s["session"]["name"] == "worker").unwrap();
    assert_eq!(created["session"]["parent"], lead_id);

    let _ = invoke_via_tools(&kernel, &lead_id, "session", json!({"action": "start", "name": "denied-w", "profile": "mock"})).await.unwrap();
    let ops2: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    let denied: OpDecideRes = call_json(
        &kernel,
        "service.test_ui_ops",
        "op_decide",
        json!({"id": &ops2.operations[0].id, "decision": "deny", "reason": "no"}),
    )
    .await
    .unwrap();
    assert_eq!(denied.operation.state, OpState::Denied);

    let _ = invoke_via_tools(&kernel, &lead_id, "session", json!({"action": "start", "name": "withdrawn-w", "profile": "mock"})).await.unwrap();
    let ops3: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    let withdrawn: OpWithdrawRes = owner_ops_call(&kernel, "op_withdraw", json!({"id": &ops3.operations[0].id}))
        .await
        .unwrap();
    assert_eq!(withdrawn.operation.state, OpState::Withdrawn);
}

#[tokio::test]
async fn e2e_ops_root_start_with_approval_required_creates_exactly_one_session() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();

    let started = invoke_via_tools(
        &kernel,
        &root_id,
        "session",
        json!({"action": "start", "name": "solo", "profile": "mock"}),
    )
    .await
    .unwrap();
    assert!(started.ok, "{}", started.output);
    let sessions: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "list_sessions",
        json!({"room_id": &room_id}),
    )
    .await
    .unwrap();
    let named = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["session"]["name"] == "solo")
        .count();
    assert_eq!(named, 1);
    let ops: OpListRes = owner_ops_call(
        &kernel,
        "op_list",
        json!({"room_id": &room_id, "all": true}),
    )
    .await
    .unwrap();
    assert!(ops.operations.is_empty());
}

#[tokio::test]
async fn e2e_ops_session_move_close_and_set_profile_pass_halt() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let child_a = start_session_id(&kernel, &room_id, "child-a", &lead_id, "").await.unwrap();
    let child_b = start_session_id(&kernel, &room_id, "child-b", &lead_id, "").await.unwrap();

    for (args, kind) in [
        (
            json!({"action": "move", "session": &child_a, "new_parent": &child_b}),
            "session.move",
        ),
        (
            json!({"action": "set_profile", "session": &child_a, "profile": "mock"}),
            "session.set_profile",
        ),
        (
            json!({"action": "close", "session": &child_a}),
            "session.close",
        ),
    ] {
        let halted = invoke_via_tools(&kernel, &lead_id, "session", args.clone())
            .await
            .unwrap();
        assert!(halted.ok && halted.summary.starts_with("requested ("), "{halted:?}");
        let pending: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id}))
            .await
            .unwrap();
        assert_eq!(pending.operations.len(), 1);
        assert_eq!(pending.operations[0].kind, kind);
        let decided: OpDecideRes = owner_ops_call(
            &kernel,
            "op_decide",
            json!({"id": &pending.operations[0].id, "decision": "allow"}),
        )
        .await
        .unwrap();
        assert_eq!(decided.operation.state, OpState::Approved);
        let retried = invoke_via_tools(&kernel, &lead_id, "session", args)
            .await
            .unwrap();
        assert!(retried.ok, "{kind}: {}", retried.output);
    }
}

async fn request_and_approve_session_op(
    kernel: &Kernel,
    caller_id: &str,
    args: Value,
) -> Result<String, KernelError> {
    let halted = invoke_via_tools(kernel, caller_id, "session", args).await?;
    if !halted.ok || !halted.summary.starts_with("requested (") {
        return Err(KernelError::plugin("unexpected_result", halted.summary));
    }
    let parsed: Value = serde_json::from_str(&halted.output)
        .map_err(|err| KernelError::plugin("bad_json", err.to_string()))?;
    let op_id = parsed["op_id"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing op_id"))?
        .to_owned();
    let decided: OpDecideRes = owner_ops_call(
        kernel,
        "op_decide",
        json!({ "id": &op_id, "decision": "allow" }),
    )
    .await?;
    if decided.operation.state != OpState::Approved {
        return Err(KernelError::plugin("bad_state", "expected approved"));
    }
    Ok(op_id)
}

#[tokio::test]
async fn e2e_ops_session_close_subtree_growth_invalidates_approval() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let child_id = start_session_id(&kernel, &room_id, "child", &lead_id, "").await.unwrap();

    let close_args = json!({ "action": "close", "session": "child" });
    let first_op = request_and_approve_session_op(&kernel, &lead_id, close_args.clone())
        .await
        .unwrap();

    let _grandchild = start_session_id(&kernel, &room_id, "grandchild", &child_id, "").await.unwrap();

    let retried = invoke_via_tools(&kernel, &lead_id, "session", close_args)
        .await
        .unwrap();
    assert!(retried.ok && retried.summary.starts_with("requested ("), "{retried:?}");
    let second_op = serde_json::from_str::<Value>(&retried.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(second_op, first_op);

    let sessions: Value = call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
        .await
        .unwrap();
    let child_row = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session"]["id"] == child_id)
        .unwrap();
    assert_eq!(child_row["session"]["state"], "open");
}

async fn replace_named_session(
    kernel: &Kernel,
    room_id: &str,
    old_id: &str,
    name: &str,
    parent_id: &str,
) -> Result<String, KernelError> {
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({ "room_id": room_id, "session_id": old_id }),
    )
    .await?;
    start_session_id(kernel, room_id, name, parent_id, "").await
}

#[tokio::test]
async fn e2e_ops_session_name_drift_invalidates_start_move_and_set_profile() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let mut target_id = start_session_id(&kernel, &room_id, "target", &lead_id, "").await.unwrap();
    let _mover_id = start_session_id(&kernel, &room_id, "mover", &lead_id, "").await.unwrap();

    for args in [
        json!({ "action": "start", "name": "spawned", "parent": "target", "profile": "mock" }),
        json!({ "action": "move", "session": "mover", "new_parent": "target" }),
        json!({ "action": "set_profile", "session": "target", "profile": "mock" }),
    ] {
        let first_op = request_and_approve_session_op(&kernel, &lead_id, args.clone())
            .await
            .unwrap();
        target_id = replace_named_session(&kernel, &room_id, &target_id, "target", &lead_id)
            .await
            .unwrap();
        let retried = invoke_via_tools(&kernel, &lead_id, "session", args)
            .await
            .unwrap();
        assert!(retried.ok && retried.summary.starts_with("requested ("), "{retried:?}");
        let second_op = serde_json::from_str::<Value>(&retried.output).unwrap()["op_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(second_op, first_op);
    }
}

#[tokio::test]
async fn e2e_ops_question_hold_answer_and_close_withdrawal() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "").await.unwrap();

    let q1: Value = call_json(
        &kernel,
        SERVICE_OPS,
        "link_question",
        json!({
            "room_id": &room_id,
            "session_id": &worker_id,
            "payload": {"action": "ask", "text": "deploy now?", "meanwhile": "running checks"}
        }),
    )
    .await
    .unwrap();
    let q1_id = q1["question"]["id"].as_str().unwrap().to_owned();
    let holds = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert!(holds.holds.iter().any(|h| h.kind == "question" && h.id == q1_id));

    let ans: QuestionAnswerRes = owner_ops_call(&kernel, "question_answer", json!({"id": &q1_id, "text": "go ahead"}))
        .await
        .unwrap();
    assert_eq!(ans.question.answer, "go ahead");
    assert!(list_resp_holds(&kernel, &worker_id).await.unwrap().holds.is_empty());
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id})).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("go ahead")));

    let _: Value = call_json(
        &kernel,
        SERVICE_OPS,
        "link_question",
        json!({
            "room_id": &room_id,
            "session_id": &worker_id,
            "payload": {"action": "ask", "text": "second q?", "meanwhile": "cleaning up"}
        }),
    )
    .await
    .unwrap();
    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_close_session", json!({"room_id": &room_id, "session_id": &worker_id}))
        .await
        .unwrap();
    let remaining: QuestionListRes = owner_ops_call(&kernel, "question_list", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(remaining.questions.len(), 1);
    assert_eq!(remaining.questions[0].id, q1_id);
    assert!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.iter().all(|h| h.kind != "question"));
}

#[derive(Default)]
struct TestTimerPlugin {
    scheduled: Mutex<Vec<ScheduleTimerReq>>,
}

impl TestTimerPlugin {
    fn scheduled(&self) -> Vec<ScheduleTimerReq> {
        self.scheduled.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl PluginInstance for TestTimerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.timer".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::TIMER.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::TIMER)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match method {
                "schedule" => {
                    let req: ScheduleTimerReq = input.parse_json()?;
                    let timer_id = req.timer_id.clone().unwrap_or_default();
                    let delay_ms = req.delay_ms;
                    self.scheduled.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                    Payload::json(&ScheduleTimerRes { timer_id, delay_ms })
                }
                "cancel" => {
                    let _req: CancelTimerReq = input.parse_json()?;
                    Payload::json(&CancelTimerRes { cancelled: true })
                }
                "cancel_owner" => {
                    let _req: CancelOwnerTimersReq = input.parse_json()?;
                    Payload::json(&CancelOwnerTimersRes { cancelled: 0 })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

async fn owner_subs_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_subs", method, input).await
}

async fn mount_subs_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<TestTimerPlugin>), KernelError> {
    let (kernel, _rooms) = mount_rooms_kernel(llm, codemode).await?;
    let timer = Arc::new(TestTimerPlugin::default());
    let _ = kernel
        .register_plugin(timer.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaSubscriptionsNativePlugin::new()), Payload::empty())
        .await?;
    Ok((kernel, timer))
}

async fn wait_for_llm_calls(
    llm: &MockLlmPlugin,
    min_calls: usize,
) -> Result<Vec<nacho_contracts::llm::CompleteReq>, KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let reqs = llm.recorded();
        if reqs.len() >= min_calls {
            return Ok(reqs);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(KernelError::plugin(
                "timeout",
                format!("timed out waiting for {min_calls} llm call(s), got {}", reqs.len()),
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn e2e_subscriptions_scheduled_wake_restart_recovery_and_idle_session_turn() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();
    assert!(llm.recorded().is_empty());

    let added: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({"scope": "room", "room_id": &room_id, "every": "1m", "wake": &worker_id}),
    )
    .await
    .unwrap();
    assert!(timer.scheduled().iter().any(|t| t.timer_id.as_deref() == Some("dyna.subscriptions.next")));

    llm.push("woke up from scheduled tick", Vec::new());

    let tick: TickRes = owner_subs_call(
        &kernel,
        "tick",
        json!({"now_ms": added.subscription.next_at_ms + 125_000}),
    )
    .await
    .unwrap();
    assert_eq!(tick.fired, 1);

    let reqs = wait_for_llm_calls(&llm, 1).await.unwrap();
    assert!(
        reqs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("hook.due") && m.content.contains("late by 125s"))
    );
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("late by 125s")));
}

#[tokio::test]
async fn e2e_subscriptions_service_feed_where_filter_dedup_and_link_subscription() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();

    let added: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({
            "scope": "room",
            "room_id": &room_id,
            "actor_session": &root_id,
            "on": ["service.message"],
            "where": ["service=alerts", "text~down"],
            "wake": &worker_id
        }),
    )
    .await
    .unwrap();
    assert_eq!(added.subscription.room_id, room_id);

    let miss: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a0", "author": "mon", "text": "all ok"}),
    )
    .await
    .unwrap();
    assert!(!miss.duplicate && miss.fired == 0);
    assert!(llm.recorded().is_empty());

    llm.push("handled alert down", Vec::new());

    let hit: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a1", "author": "mon", "text": "primary db down"}),
    )
    .await
    .unwrap();
    assert!(!hit.duplicate && hit.fired == 1);

    let reqs = wait_for_llm_calls(&llm, 1).await.unwrap();
    assert!(
        reqs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("primary db down"))
    );
    let turns_after_hit = reqs.len();

    let dup: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a1", "author": "mon", "text": "primary db down"}),
    )
    .await
    .unwrap();
    assert!(dup.duplicate && dup.fired == 0);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(llm.recorded().len(), turns_after_hit);
}

#[tokio::test]
async fn e2e_subscriptions_session_close_cleanup() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();

    let _: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({
            "scope": "session",
            "room_id": &room_id,
            "session_id": &worker_id,
            "actor_session": &worker_id,
            "every": "5m",
            "wake": &worker_id
        }),
    )
    .await
    .unwrap();
    let keep: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({"scope": "room", "room_id": &room_id, "every": "5m", "wake": &root_id}),
    )
    .await
    .unwrap();

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap();

    let remaining: SubListRes = owner_subs_call(&kernel, "list", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(remaining.subscriptions.len(), 1);
    assert_eq!(remaining.subscriptions[0].id, keep.subscription.id);
}

const SERVICE_WORKFLOWS: &str = "service.dyna_workflows";

#[derive(Default)]
struct TestWorkflowsPlugin {
    ctx: Mutex<Option<Context>>,
    deliver_post_replies: Mutex<VecDeque<bool>>,
    delivered_posts: Mutex<Vec<Value>>,
    sub_events: Mutex<Vec<Value>>,
    sub_lifecycle: Mutex<Vec<Value>>,
    session_events: Mutex<Vec<(String, Value)>>,
    event_notify: Arc<Notify>,
}

impl TestWorkflowsPlugin {
    async fn call_rooms(&self, method: &str, body: Value) -> Result<Value, KernelError> {
        let ctx = self
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "wf not mounted"))?;
        ctx.call_service(SERVICE_ROOMS, method, Payload::json(&body)?)
            .await?
            .parse_json()
    }

    async fn call_subs(&self, method: &str, body: Value) -> Result<Value, KernelError> {
        let ctx = self
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "wf not mounted"))?;
        ctx.call_service(SERVICE_SUBS, method, Payload::json(&body)?)
            .await?
            .parse_json()
    }

    async fn wait_for_settled(&self) -> Option<Value> {
        for _ in 0..50 {
            if let Some((_, val)) = self
                .session_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(t, _)| t == TOPIC_SESSION_TURN_SETTLED)
                .cloned()
            {
                return Some(val);
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.event_notify.notified()).await;
        }
        None
    }
}

impl PluginInstance for TestWorkflowsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.workflows".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_WORKFLOWS.to_owned()],
            requires: vec![SERVICE_ROOMS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_WORKFLOWS)?;
            let _ = ctx.subscribe(TOPIC_SESSION_STEP)?;
            let _ = ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let val: Value = input.parse_json()?;
            match method {
                "deliver_post" => {
                    self.delivered_posts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(val);
                    let ok = self
                        .deliver_post_replies
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop_front()
                        .unwrap_or(true);
                    Payload::json(&json!({ "delivered": ok }))
                }
                "on_subscription_event" => {
                    self.sub_events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(val);
                    Payload::json(&json!({ "ok": true }))
                }
                "on_subscription_lifecycle" => {
                    self.sub_lifecycle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(val);
                    Payload::json(&json!({ "ok": true }))
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }

    fn on_event<'a>(&'a self, topic: &'a str, data: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        let topic_owned = topic.to_owned();
        Box::pin(async move {
            let val: Value = data.parse_json().unwrap_or(Value::Null);
            self.session_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((topic_owned, val));
            self.event_notify.notify_waiters();
            Ok(())
        })
    }
}

#[tokio::test]
async fn e2e_workflow_hooks_handler_service_step_budget_and_events() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let wf = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel.register_plugin(wf.clone() as Arc<dyn PluginInstance>, Payload::empty()).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();

    let run = wf
        .call_rooms(
            "start_session",
            json!({"room_id": &room_id, "name": "wf-1", "parent": &root_id, "profile": "mock", "handler_service": SERVICE_WORKFLOWS, "handler_owner": "dyna.workflows", "parent_only_messaging": true}),
        )
        .await
        .unwrap();
    assert_eq!(run["session"]["handler_owner"], "dyna.workflows");

    wf.deliver_post_replies.lock().unwrap().push_back(true);
    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "steer wf", "mentions": ["@wf-1"]}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(llm.recorded().is_empty());
    let posts = wf.delivered_posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["handler_owner"], "dyna.workflows");

    llm.push("step 1", vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: json!({"code": "echo ok"}).to_string() }]);
    llm.push("worker final", Vec::new());

    let worker = wf
        .call_rooms(
            "start_session",
            json!({"room_id": &room_id, "name": "w1", "parent": run["session"]["id"], "profile": "mock", "brief": "run steps", "step_budget": 1, "isolated_context": true}),
        )
        .await
        .unwrap();
    let worker_id = worker["session"]["id"].as_str().unwrap().to_owned();
    let settled = wf.wait_for_settled().await.unwrap();
    assert_eq!(settled["session_id"], worker_id);
    assert_eq!(settled["outcome"], "completed");
    assert_eq!(settled["final_text"], "worker final");

    let step_count = wf.session_events.lock().unwrap().iter().filter(|(t, _)| t == TOPIC_SESSION_STEP).count();
    assert!(step_count >= 2);
    let llm_reqs = llm.recorded();
    assert!(!llm_reqs[0].messages.iter().any(|m| m.content.contains("Contacts:")));
}

#[tokio::test]
async fn e2e_subscriptions_deliver_service_event_and_lifecycle() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let wf = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel.register_plugin(wf.clone() as Arc<dyn PluginInstance>, Payload::empty()).await.unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel).await.unwrap();

    let added = wf
        .call_subs(
            "add",
            json!({"scope": "room", "room_id": &room_id, "on": ["service.message"], "deliver_service": SERVICE_WORKFLOWS, "deliver_owner": "dyna.workflows", "key": "alerts", "latest": true}),
        )
        .await
        .unwrap();
    let sub_id = added["subscription"]["id"].as_str().unwrap().to_owned();
    assert_eq!(added["subscription"]["deliver_owner"], "dyna.workflows");

    let hit: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "m1", "author": "mon", "text": "disk full"}),
    )
    .await
    .unwrap();
    assert_eq!(hit.fired, 1);
    assert!(llm.recorded().is_empty());

    let evs = wf.sub_events.lock().unwrap().clone();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["deliver_owner"], "dyna.workflows");
    assert_eq!(evs[0]["key"], "alerts");

    let _ = wf.call_subs("set_enabled", json!({"id": &sub_id, "enabled": false})).await.unwrap();
    let _ = wf.call_subs("update", json!({"id": &sub_id, "key": "alerts2"})).await.unwrap();
    let _ = wf.call_subs("remove", json!({"id": &sub_id})).await.unwrap();
    let lc = wf.sub_lifecycle.lock().unwrap().clone();
    assert_eq!(lc.len(), 3);
    assert_eq!(lc[0]["action"], "set_enabled");
    assert_eq!(lc[1]["action"], "update");
    assert_eq!(lc[2]["action"], "remove");
}

async fn mount_restartable_rooms_kernel(
    storage: Arc<MemoryStoragePlugin>,
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    let kernel = Kernel::new();
    let _ = kernel.register_plugin(storage, Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(SessionLogNativePlugin::new()), Payload::empty()).await?;
    let _ = kernel.register_plugin(llm, Payload::empty()).await?;
    let _ = kernel.register_plugin(codemode, Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(MockComputePlugin), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(support::MockRuntimesPlugin::default()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(MockProfilesPlugin), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(DynaRoomsNativePlugin::new()), Payload::empty()).await?;
    Ok(kernel)
}

#[tokio::test]
async fn e2e_restart_before_turn_claims_input() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let kernel1 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm1),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await
    .unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel1).await.unwrap();
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_set_paused", json!({"room_id": &room_id, "paused": true}))
        .await
        .unwrap();
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    drop(kernel1);
    assert!(llm1.recorded().is_empty());

    {
        let mut guard = storage.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(&("dyna_rooms_meta".to_owned(), format!("room:{room_id}"))).unwrap();
        entry.0["paused"] = json!(false);
    }

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("hello after restart", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await
    .unwrap();

    let feed = wait_for_feed_text(&kernel2, &room_id, "hello after restart").await.unwrap();
    let owner_posts = feed.iter().filter(|e| e["from"]["kind"] == "owner").count();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!((owner_posts, reply_posts), (1, 1));
}

#[tokio::test]
async fn e2e_restart_mid_turn_redelivers_once_with_restart_notice() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cm1 = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
        ..MockCodeModePlugin::default()
    });
    let kernel1 = mount_restartable_rooms_kernel(Arc::clone(&storage), Arc::clone(&llm1), cm1)
        .await
        .unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel1).await.unwrap();
    llm1.push(
        "working",
        vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: r#"{"code":"sleep"}"#.to_owned() }],
    );
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    entered.notified().await;
    drop(kernel1);

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("hello after restart", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await
    .unwrap();

    let feed = wait_for_feed_text(&kernel2, &room_id, "hello after restart").await.unwrap();
    let reqs = llm2.recorded();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].messages.iter().any(|m| m.content.contains("say hi")));
    assert!(reqs[0].messages.iter().any(|m| m.content.contains("Continue your open work until done or blocked")));
    let owner_posts = feed.iter().filter(|e| e["from"]["kind"] == "owner").count();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!((owner_posts, reply_posts), (1, 1));
    assert!(!feed.iter().any(|e| e["post"]["text"].as_str().is_some_and(|t| t.contains("turn failed"))));
}

#[tokio::test]
async fn e2e_restart_after_turn_posted_does_not_repeat() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cm1 = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
        ..MockCodeModePlugin::default()
    });
    let kernel1 = mount_restartable_rooms_kernel(Arc::clone(&storage), Arc::clone(&llm1), cm1)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel1).await.unwrap();
    llm1.push(
        "working",
        vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: r#"{"code":"sleep"}"#.to_owned() }],
    );
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    entered.notified().await;
    let started: Vec<Value> = call_json(&kernel1, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(
        started.iter().filter(|e| e["post"]["text"].as_str().is_some_and(|t| t.ends_with(" woke."))).count(),
        1
    );

    let post_res = invoke_session_tool(&kernel1, &root_id, "post", json!({"text": "hello after restart"}))
        .await
        .unwrap();
    assert!(post_res.ok);
    drop(kernel1);

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("should not run", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(llm2.recorded().is_empty());
    let feed: Vec<Value> = call_json(&kernel2, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!(reply_posts, 1);
    assert_eq!(feed.iter().filter(|e| e["post"]["text"].as_str().is_some_and(|t| t.ends_with(" woke."))).count(), 1);
    assert!(!feed.iter().any(|e| {
        e["from"]["kind"] == "engine" && !e["post"]["text"].as_str().is_some_and(|t| t.ends_with(" woke."))
    }));
}

#[derive(Default)]
struct CloseDuringPreparation {
    ctx: Mutex<Option<Context>>,
    target: Mutex<Option<(String, String)>>,
}

impl PluginInstance for CloseDuringPreparation {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.close-during-preparation".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_PROFILES.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_PROFILES)?;
            let _ = ctx.intercept("dyna.profiles.lookup", 0)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != "dyna.profiles.lookup" {
                return Ok(InterceptOutcome::Pass(data));
            }
            let input: Value = if data.body.is_empty() {
                Value::Null
            } else {
                data.parse_json()?
            };
            let method = input["method"].as_str().unwrap_or_default().to_owned();
            if method == "resolve" {
                self.close_target().await?;
            }
            let out = match method.as_str() {
                "resolve" => json!({ "model_config": mock_model_config() }),
                "get" => json!({ "profile": { "name": input["name"] } }),
                other => return Err(KernelError::plugin("unknown_method", other)),
            };
            Ok(InterceptOutcome::Halt(Payload::json(&out)?))
        })
    }
}

impl CloseDuringPreparation {
    fn arm(&self, room_id: &str, session_id: &str) {
        *self.target.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((room_id.to_owned(), session_id.to_owned()));
    }

    async fn close_target(&self) -> Result<(), KernelError> {
        let armed = self
            .target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some((room_id, session_id)) = armed else {
            return Ok(());
        };
        let ctx = self
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "closer is not mounted"))?;
        let body = Payload::json(&json!({ "room_id": room_id, "session_id": session_id }))?;
        let _ = ctx
            .call_service("service.test_owner", "owner_close_session", body)
            .await?;
        Ok(())
    }
}

#[derive(Default)]
struct CloseAtPreTurn {
    ctx: Mutex<Option<Context>>,
    target: Mutex<Option<(String, String)>>,
}

impl PluginInstance for CloseAtPreTurn {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.close-at-pre-turn".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(topics::AGENT_PRE_TURN, 1)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != topics::AGENT_PRE_TURN {
                return Ok(InterceptOutcome::Pass(data));
            }
            let input: Value = if data.body.is_empty() {
                Value::Null
            } else {
                data.parse_json()?
            };
            let session_id = input["session_id"].as_str().unwrap_or_default();
            let armed = self.target.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mounted = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((room_id, target)) = armed
                && target == session_id
                && let Some(ctx) = mounted
            {
                *self.target.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let body = Payload::json(&json!({ "room_id": room_id, "session_id": target }))?;
                let _ = ctx
                    .call_service("service.test_owner", "owner_close_session", body)
                    .await?;
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }
}

impl CloseAtPreTurn {
    fn arm(&self, room_id: &str, session_id: &str) {
        *self.target.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((room_id.to_owned(), session_id.to_owned()));
    }
}

async fn mount_close_on_prepare_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<CloseDuringPreparation>), KernelError> {
    let kernel = Kernel::new();
    let _ = kernel
        .register_plugin(Arc::new(MemoryStoragePlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(SessionLogNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel.register_plugin(llm, Payload::empty()).await?;
    let _ = kernel.register_plugin(codemode, Payload::empty()).await?;
    let _ = kernel
        .register_plugin(Arc::new(MockComputePlugin), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(support::MockRuntimesPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty())
        .await?;
    let closer = Arc::new(CloseDuringPreparation::default());
    let _ = kernel
        .register_plugin(Arc::clone(&closer) as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(
            Arc::new(DynaRoomsNativePlugin::new()) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await?;
    Ok((kernel, closer))
}

async fn read_checkpoint(kernel: &Kernel, session_id: &str) -> Result<Value, KernelError> {
    let res: Value = call_json(
        kernel,
        services::SESSION,
        "get_checkpoint",
        json!({ "session_id": session_id }),
    )
    .await?;
    Ok(res["checkpoint"].clone())
}

fn checkpoint_phase(checkpoint: &Value) -> String {
    checkpoint["phase"]["phase"].as_str().unwrap_or("").to_owned()
}

async fn wait_for_terminal_checkpoint(kernel: &Kernel, session_id: &str) -> Result<Value, KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let checkpoint = read_checkpoint(kernel, session_id).await?;
        if matches!(
            checkpoint_phase(&checkpoint).as_str(),
            "completed" | "failed" | "idle"
        ) {
            return Ok(checkpoint);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(KernelError::plugin(
                "timeout",
                format!("no terminal checkpoint for {session_id}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn e2e_close_during_turn_preparation_leaves_the_model_and_tools_idle() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, closer) =
        mount_close_on_prepare_kernel(Arc::clone(&llm), Arc::clone(&codemode))
            .await
            .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    closer.arm(&room_id, &worker_id);

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !ran_tools_for(codemode.as_ref(), &worker_id),
        "a tool ran for the closed session"
    );
    let checkpoint = read_checkpoint(&kernel, &worker_id).await.unwrap();
    assert!(
        checkpoint.is_null(),
        "the turn reached the durable loop after the close: {checkpoint:?}"
    );
}

#[tokio::test]
async fn e2e_close_at_pre_turn_keeps_the_started_turn_idle() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(Arc::clone(&llm), Arc::clone(&codemode))
        .await
        .unwrap();
    let closer = Arc::new(CloseAtPreTurn::default());
    let _ = kernel
        .register_plugin(Arc::clone(&closer) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    closer.arm(&room_id, &worker_id);

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({ "room_id": &room_id, "text": "go", "mentions": ["@worker"] }),
    )
    .await
    .unwrap();

    let checkpoint = wait_for_terminal_checkpoint(&kernel, &worker_id).await.unwrap();
    let messages = checkpoint["messages"].as_array().cloned().unwrap_or_default();
    assert!(
        messages.iter().all(|message| message["role"] != "assistant"),
        "the model answered after the close landed between pre-turn and the prompt: {messages:?}"
    );
    assert!(
        !ran_tools_for(&codemode, &worker_id),
        "a tool ran for the closed session"
    );
    assert_eq!(
        checkpoint_phase(&checkpoint),
        "completed",
        "the loop reached the model instead of stopping: {checkpoint:?}"
    );
    assert_eq!(checkpoint["phase"]["answer"], "Stopped.");
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert!(!feed.iter().any(|e| e["post"]["text"] == "worker woke."));
}

#[tokio::test]
async fn e2e_pre_turn_aborts_a_turn_for_a_closed_room_session() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let spare_id = start_session_id(&kernel, &room_id, "spare", &root_id, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &worker_id }),
    )
    .await
    .unwrap();

    let closed = emit_pre_turn(&kernel, &worker_id).await.unwrap();
    assert_eq!(closed["abort_reason"], "session closed");
    let open = emit_pre_turn(&kernel, &spare_id).await.unwrap();
    assert!(open.get("abort_reason").is_none(), "{open:?}");
    let outside = emit_pre_turn(&kernel, "ses_not_in_a_room").await.unwrap();
    assert!(outside.get("abort_reason").is_none(), "{outside:?}");
}

async fn emit_pre_turn(kernel: &Kernel, session_id: &str) -> Result<Value, KernelError> {
    let payload = Payload::json(&json!({
        "session_id": session_id,
        "turn_id": 1,
        "model_config": mock_model_config(),
    }))?;
    kernel
        .emit(topics::AGENT_PRE_TURN, payload)
        .await?
        .parse_json()
}

#[tokio::test]
async fn e2e_ui_update_cancels_a_starting_turn_of_a_closed_room_session() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let spare_id = start_session_id(&kernel, &room_id, "spare", &root_id, "")
        .await
        .unwrap();
    let quiet_id = start_session_id(&kernel, &room_id, "quiet", &root_id, "")
        .await
        .unwrap();
    for id in [&worker_id, &quiet_id] {
        let _: Value = call_json(
            &kernel,
            SERVICE_ROOMS,
            "owner_close_session",
            json!({ "room_id": &room_id, "session_id": id }),
        )
        .await
        .unwrap();
    }

    emit_ui(&kernel, &worker_id, LoopPhase::PendingModel)
        .await
        .unwrap();
    assert_eq!(
        turn_detail(&kernel, &worker_id).await.unwrap(),
        Some("cancel requested".to_owned())
    );

    emit_ui(&kernel, &spare_id, LoopPhase::PendingModel)
        .await
        .unwrap();
    assert_eq!(turn_detail(&kernel, &spare_id).await.unwrap(), None);

    emit_ui(
        &kernel,
        &quiet_id,
        LoopPhase::Completed {
            answer: "done".to_owned(),
        },
    )
    .await
    .unwrap();
    assert_eq!(turn_detail(&kernel, &quiet_id).await.unwrap(), None);
}

async fn emit_ui(kernel: &Kernel, session_id: &str, phase: LoopPhase) -> Result<(), KernelError> {
    let payload = Payload::json(&json!({
        "session_id": session_id,
        "turn_id": 1,
        "step": 0,
        "phase": phase,
    }))?;
    let _ = kernel.emit(topics::UI_UPDATED, payload).await;
    Ok(())
}

fn ran_tools_for(codemode: &MockCodeModePlugin, session_id: &str) -> bool {
    codemode
        .runs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|id| id == session_id)
}

async fn turn_detail(kernel: &Kernel, session_id: &str) -> Result<Option<String>, KernelError> {
    let status: Value = call_json(
        kernel,
        services::LOOP,
        "turn_status",
        json!({ "session_id": session_id }),
    )
    .await?;
    Ok(status["detail"].as_str().map(str::to_owned))
}
