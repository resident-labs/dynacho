use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, REGISTER_PROVIDER, UPSERT_ACCOUNT};
use dyna_jobs::{BoxedStreamTransport, DynaJobsNativePlugin, SandboxFrame};
use nacho_contracts::agent::LoopCheckpoint;
use nacho_contracts::llm::{CompleteReq, CompleteRes, ToolCall};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetRes, KvPutReq};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::codemode_pr1_mounted::{ConfigurableCompute, CountingTool, ScriptedTransport};
use crate::boot::DynachoHost;
use crate::config::PluginsConfig;

const MOCK_MODEL_SVC: &str = "service.test_pr1_mock_model";
const ACCOUNT: &str = "pr1-mock-account";

struct ScriptedModelProvider {
    requests: Mutex<Vec<CompleteReq>>,
    responses: Mutex<VecDeque<CompleteRes>>,
}

impl ScriptedModelProvider {
    fn new(responses: Vec<CompleteRes>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        }
    }
}

impl PluginInstance for ScriptedModelProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.pr1-mock-model".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MOCK_MODEL_SVC.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MOCK_MODEL_SVC)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!((service, method), (MOCK_MODEL_SVC, "complete"));
            self.requests.lock().unwrap().push(input.parse_json()?);
            let res = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(CompleteRes {
                    content: "done".to_owned(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".to_owned(),
                    usage: None,
                });
            Payload::json(&res)
        })
    }
}

async fn call_void(kernel: &Kernel, service: &str, method: &str, body: Value) {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap();
}

async fn call_json<T: DeserializeOwned>(kernel: &Kernel, service: &str, method: &str, body: Value) -> T {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

struct MountedProfileRig {
    host: DynachoHost,
    room: String,
    sid: String,
    model: Arc<ScriptedModelProvider>,
    tool: Arc<CountingTool>,
}

async fn seed_mock_account_and_profile(kernel: &Kernel, codemode_only: bool) {
    call_void(
        kernel,
        ACCOUNTS_SERVICE,
        REGISTER_PROVIDER,
        json!({
            "plugin_id": "test.pr1-mock-model",
            "provider": {"id": "mock", "name": "Mock", "icon": "", "service": MOCK_MODEL_SVC}
        }),
    )
    .await;
    call_void(
        kernel,
        ACCOUNTS_SERVICE,
        UPSERT_ACCOUNT,
        json!({
            "id": ACCOUNT, "provider_id": "mock", "label": "Mock",
            "identity": "mock@local.test", "state": "active"
        }),
    )
    .await;
    call_void(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({"profile": {
            "name": "mock", "provider": "mock", "model": "mock", "codemode_only": codemode_only
        }}),
    )
    .await;
}

async fn boot_profile_rig(
    codemode_only: bool,
    responses: Vec<CompleteRes>,
    stream_frames: Vec<SandboxFrame>,
) -> MountedProfileRig {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let kernel = &host.kernel;
    let compute = Arc::new(ConfigurableCompute::new());
    let model = Arc::new(ScriptedModelProvider::new(responses));
    let tool = Arc::new(CountingTool::default());
    let (transport, _) = ScriptedTransport::from_frames(stream_frames);
    for id in [
        dyna_jobs::manifest::ID,
        "nacho.runtime.cloudflare",
        "dyna.runtime-boat",
        "dyna.runtime-incus",
    ] {
        let _ = kernel.unload(id).await;
    }
    for plugin in [
        compute as Arc<dyn PluginInstance>,
        Arc::clone(&model) as Arc<dyn PluginInstance>,
        Arc::clone(&tool) as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(
            transport as Arc<dyn BoxedStreamTransport>,
        )) as Arc<dyn PluginInstance>,
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    seed_mock_account_and_profile(kernel, codemode_only).await;
    let created: Value = call_json(
        kernel,
        "service.dyna_rooms",
        "create_room",
        json!({"name": "pr1-profiles-flow", "root_profile": "mock"}),
    )
    .await;
    MountedProfileRig {
        host,
        room: created["room"]["id"].as_str().unwrap().to_owned(),
        sid: created["root_session"]["id"].as_str().unwrap().to_owned(),
        model,
        tool,
    }
}

async fn seed_parked_pending_exec_with_config(
    kernel: &Kernel,
    (room, sid): (&str, &str),
    staged_codemode: Option<bool>,
    model_config: Value,
) {
    if let Some(codemode_only) = staged_codemode {
        let alias = format!("turn:{sid}:parked-1");
        call_void(
            kernel,
            services::STORAGE,
            "kv_put",
            serde_json::to_value(KvPutReq {
                namespace: "dyna_profiles".to_owned(),
                key: format!("staged_api_turn:{sid}"),
                value: json!({
                    "alias": alias,
                    "binding": { "provider_id": "mock", "model": "mock", "codemode_only": codemode_only },
                    "account_id": ACCOUNT, "target_service": MOCK_MODEL_SVC
                }),
            })
            .unwrap(),
        )
        .await;
    }
    let checkpoint: LoopCheckpoint = serde_json::from_value(json!({
        "session_id": sid, "turn_id": 1, "step": 1, "max_steps": 32,
        "phase": { "phase": "pending_exec", "call_id": "tc_1", "code": "", "language": "tool", "backend": "auto" },
        "model_config": model_config,
        "messages": [
            { "role": "user", "content": "run probe_tool" },
            { "role": "assistant", "content": "", "tool_calls": [{ "id": "tc_1", "name": "probe_tool", "arguments": "{}" }] }
        ]
    }))
    .unwrap();
    call_void(kernel, services::SESSION, "save_checkpoint", json!({ "session_id": sid, "checkpoint": checkpoint })).await;
    call_void(kernel, "service.dyna_rooms", "set_session_paused", json!({ "room_id": room, "session_id": sid, "paused": true })).await;
    let key = format!("sess:{sid}");
    let mut rt = call_json::<KvGetRes>(kernel, services::STORAGE, "kv_get", json!({ "namespace": "dyna_rooms_sess", "key": key })).await.value.unwrap();
    rt["active_turn"] = json!({ "turn_id": "parked-1", "started_at_ms": 1, "start_feed_seq": 0, "parked": true, "steps_completed": 1 });
    call_void(kernel, services::STORAGE, "kv_put", json!({ "namespace": "dyna_rooms_sess", "key": key, "value": rt })).await;
}

async fn seed_parked_pending_exec(kernel: &Kernel, room: &str, sid: &str, codemode_only: bool) {
    let model_config = json!({
        "provider": dyna_profiles::SERVICE,
        "model": format!("turn:{sid}:parked-1"),
        "account_id": ACCOUNT
    });
    seed_parked_pending_exec_with_config(kernel, (room, sid), Some(codemode_only), model_config)
        .await;
}

async fn wait_active_turn_cleared(kernel: &Kernel, sid: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let rt = call_json::<KvGetRes>(
                kernel,
                services::STORAGE,
                "kv_get",
                json!({ "namespace": "dyna_rooms_sess", "key": format!("sess:{sid}") }),
            )
            .await
            .value
            .unwrap();
            if rt["active_turn"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("parked turn did not settle");
}

#[tokio::test]
async fn parked_pending_exec_rejects_legacy_narrow_record_and_resumes_ordinary_record() {
    let legacy = boot_profile_rig(true, Vec::new(), Vec::new()).await;
    seed_parked_pending_exec(&legacy.host.kernel, &legacy.room, &legacy.sid, true).await;
    let _: Value = call_json(
        &legacy.host.kernel,
        "service.dyna_rooms",
        "set_session_paused",
        json!({ "room_id": legacy.room, "session_id": legacy.sid, "paused": false }),
    )
    .await;
    wait_active_turn_cleared(&legacy.host.kernel, &legacy.sid).await;
    assert_eq!(
        legacy.tool.calls.load(Ordering::SeqCst),
        0,
        "legacy invalid narrow turn must not execute pending direct tool calls"
    );
    legacy.host.shutdown().await;

    let ordinary = boot_profile_rig(
        false,
        vec![CompleteRes {
            content: "ordinary-resumed".to_owned(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            usage: None,
        }],
        Vec::new(),
    )
    .await;
    seed_parked_pending_exec(&ordinary.host.kernel, &ordinary.room, &ordinary.sid, false).await;
    let _: Value = call_json(
        &ordinary.host.kernel,
        "service.dyna_rooms",
        "set_session_paused",
        json!({ "room_id": ordinary.room, "session_id": ordinary.sid, "paused": false }),
    )
    .await;
    wait_active_turn_cleared(&ordinary.host.kernel, &ordinary.sid).await;
    assert_eq!(
        ordinary.tool.calls.load(Ordering::SeqCst),
        1,
        "valid frozen ordinary turn must resume and invoke its pending tool"
    );
    ordinary.host.shutdown().await;
}

#[tokio::test]
async fn parked_missing_staged_record_refuses_while_non_profiles_route_skips_stale_record() {
    let missing = boot_profile_rig(true, Vec::new(), Vec::new()).await;
    let missing_cfg = json!({
        "provider": dyna_profiles::SERVICE,
        "model": format!("turn:{}:missing", missing.sid),
        "account_id": ACCOUNT
    });
    seed_parked_pending_exec_with_config(&missing.host.kernel, (&missing.room, &missing.sid), None, missing_cfg).await;
    call_void(
        &missing.host.kernel,
        "service.dyna_rooms",
        "set_session_paused",
        json!({ "room_id": missing.room, "session_id": missing.sid, "paused": false }),
    )
    .await;
    wait_active_turn_cleared(&missing.host.kernel, &missing.sid).await;
    assert_eq!(
        missing.tool.calls.load(Ordering::SeqCst),
        0,
        "parked staged alias with missing staged record must not invoke pending tools"
    );
    missing.host.shutdown().await;

    let non_profiles = boot_profile_rig(
        false,
        vec![CompleteRes {
            content: "direct-route-resumed".to_owned(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            usage: None,
        }],
        Vec::new(),
    )
    .await;
    let direct_cfg = json!({ "provider": MOCK_MODEL_SVC, "model": "mock" });
    seed_parked_pending_exec_with_config(
        &non_profiles.host.kernel,
        (&non_profiles.room, &non_profiles.sid),
        Some(true),
        direct_cfg,
    )
    .await;
    call_void(
        &non_profiles.host.kernel,
        "service.dyna_rooms",
        "set_session_paused",
        json!({ "room_id": non_profiles.room, "session_id": non_profiles.sid, "paused": false }),
    )
    .await;
    wait_active_turn_cleared(&non_profiles.host.kernel, &non_profiles.sid).await;
    assert_eq!(
        non_profiles.tool.calls.load(Ordering::SeqCst),
        1,
        "parked non-Profiles route must ignore obsolete staged record and resume normally"
    );
    non_profiles.host.shutdown().await;
}

async fn wait_feed_text(kernel: &Kernel, room: &str, expected: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let feed: Vec<Value> = call_json(kernel, "service.dyna_rooms", "read_feed", json!({ "room_id": room })).await;
            if feed.iter().any(|entry| entry["post"]["text"] == expected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native codemode turn did not complete");
}

#[tokio::test]
async fn native_codemode_only_profile_declares_single_enriched_code_exec_and_runs_boxed_call() {
    let rig = boot_profile_rig(
        true,
        vec![
            CompleteRes {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "code_exec".to_owned(),
                    arguments: json!({
                        "code": "return await tools.probe_tool({});",
                        "description": "call probe_tool via codemode",
                        "language": "js"
                    })
                    .to_string(),
                }],
                finish_reason: "tool_calls".to_owned(),
                usage: None,
            },
            CompleteRes {
                content: "codemode-turn-done".to_owned(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            },
        ],
        vec![
            SandboxFrame::ToolReq {
                id: "1".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({ "name": "probe_tool", "arguments": {} }),
            },
            SandboxFrame::Stdout { chunk: "boxed-ok\n".to_owned() },
            SandboxFrame::Exit { code: 0, output_truncated: false },
        ],
    )
    .await;

    let _: Value = call_json(
        &rig.host.kernel,
        "service.dyna_rooms",
        "owner_post",
        json!({ "room_id": rig.room, "text": "run probe_tool in codemode" }),
    )
    .await;
    wait_feed_text(&rig.host.kernel, &rig.room, "codemode-turn-done").await;

    {
        let reqs = rig.model.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        for req in reqs.iter() {
            assert_eq!(req.tools.len(), 1);
            assert_eq!(req.tools[0].name, "code_exec");
            assert!(req.tools[0].description.contains("tools.*"));
        }
    }
    assert_eq!(rig.tool.calls.load(Ordering::SeqCst), 1);
    assert_native_boxed_subcall_bound_in_session_and_ui(&rig.host.kernel, &rig.room, &rig.sid).await;
    rig.host.shutdown().await;
}

async fn wait_session_subcall_events(kernel: &Kernel, sid: &str) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let res: Value = call_json(
                kernel,
                services::SESSION,
                "get_events",
                json!({ "session_id": sid, "after_seq": 0, "limit": 200 }),
            )
            .await;
            let list = res["events"].as_array().cloned().unwrap_or_default();
            if list.iter().any(|e| e["kind"] == dyna_session_contracts::EVENT_BOXED_SUBCALL) {
                return list;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("boxed_subcall event did not land in session log")
}

async fn assert_native_boxed_subcall_bound_in_session_and_ui(
    kernel: &Kernel,
    room: &str,
    sid: &str,
) {
    let events = wait_session_subcall_events(kernel, sid).await;
    let subcall = events
        .iter()
        .find(|e| e["kind"] == dyna_session_contracts::EVENT_BOXED_SUBCALL)
        .unwrap();
    let run_id = subcall["payload"]["run_id"].as_str().unwrap();
    assert_eq!(subcall["payload"]["tool"], "probe_tool");
    let tool_res = events
        .iter()
        .find(|e| e["kind"] == "tool_result" && e["payload"]["call_id"] == "call_1")
        .unwrap();
    assert_eq!(tool_res["payload"]["result"]["backend_used"], "sandbox");
    assert_eq!(tool_res["payload"]["result"]["run_id"], run_id);

    kernel
        .register_plugin(Arc::new(dyna_rooms_ui::DynaRoomsUiNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    call_void(
        kernel,
        services::STORAGE,
        "kv_put",
        json!({
            "namespace": "dyna_ui_state",
            "key": "selection",
            "value": { "active_room_id": room, "active_session_id": sid }
        }),
    )
    .await;
    let surface: Value = call_json(
        kernel,
        "service.dyna_rooms_ui",
        "render_ui",
        json!({ "slot": "dyna_rooms_session" }),
    )
    .await;
    let tool_node = find_json_collapsible(&surface, "tool-call_1").expect("tool-call_1 missing");
    let tool_raw = serde_json::to_string(tool_node).unwrap();
    assert!(tool_raw.contains("probe_tool") && tool_raw.contains("\"width\":36"));
}

fn find_json_collapsible<'a>(val: &'a Value, id: &str) -> Option<&'a Value> {
    if val.get("type").and_then(Value::as_str) == Some("collapsible")
        && val.get("id").and_then(Value::as_str) == Some(id)
    {
        return Some(val);
    }
    match val {
        Value::Object(map) => map.values().find_map(|v| find_json_collapsible(v, id)),
        Value::Array(items) => items.iter().find_map(|v| find_json_collapsible(v, id)),
        _ => None,
    }
}
