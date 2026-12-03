use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, AccountState, UPSERT_ACCOUNT, UpsertAccountReq};
use dyna_rooms_ui::DynaRoomsUiNativePlugin;
use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::llm::{ModelConfig, ToolDef};
use nacho_contracts::session::{GetEventsReq, GetEventsRes};
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::tools::{InvokeToolRes, RegisterToolReq};
use nacho_contracts::ui::UiActionRes;
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;

const PROBE_PLUGIN_ID: &str = "test.room-stop-probe";
const PROBE_SERVICE: &str = "service.test_room_stop_probe";
const BLOCKING_TOOL: &str = "blocking_probe";

const FAKE_ACP_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, sys, threading, urllib.request

mcp_url = None
mcp_auth = None
pending_prompt_id = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_blocking_tool():
    body = json.dumps({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "blocking_probe", "arguments": {}},
    }).encode("utf-8")
    req = urllib.request.Request(
        mcp_url,
        data=body,
        headers={"Content-Type": "application/json", "Authorization": mcp_auth},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            resp.read()
    except Exception:
        pass

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
    elif method == "session/new":
        for srv in params.get("mcpServers") or []:
            if srv.get("name") == "sandbox":
                mcp_url = srv.get("url")
                for h in srv.get("headers") or []:
                    if str(h.get("name", "")).lower() == "authorization":
                        mcp_auth = h.get("value")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": "acp_room_stop_1"}})
    elif method in ("session/set_config_option", "session/set_model"):
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
    elif method == "session/prompt":
        pending_prompt_id = req_id
        threading.Thread(target=call_blocking_tool, daemon=True).start()
    elif method == "session/cancel":
        if pending_prompt_id is not None:
            pid = pending_prompt_id
            pending_prompt_id = None
            send({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "cancelled"}})
"#;

struct StopProbeState {
    cancelled_events: Mutex<Vec<Value>>,
    done_events: Mutex<Vec<Value>>,
    tool_entered: AtomicBool,
    tool_released: AtomicBool,
    tool_finished: AtomicBool,
    entered_notify: Notify,
    release_notify: Notify,
}

impl StopProbeState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled_events: Mutex::new(Vec::new()),
            done_events: Mutex::new(Vec::new()),
            tool_entered: AtomicBool::new(false),
            tool_released: AtomicBool::new(false),
            tool_finished: AtomicBool::new(false),
            entered_notify: Notify::new(),
            release_notify: Notify::new(),
        })
    }

    async fn wait_tool_entered(&self) {
        let notified = self.entered_notify.notified();
        if !self.tool_entered.load(Ordering::SeqCst) {
            notified.await;
        }
    }

    async fn wait_tool_released(&self) {
        let notified = self.release_notify.notified();
        if !self.tool_released.load(Ordering::SeqCst) {
            notified.await;
        }
    }

    fn release_tool(&self) {
        self.tool_released.store(true, Ordering::SeqCst);
        self.release_notify.notify_waiters();
    }
}

struct StopProbePlugin {
    state: Arc<StopProbeState>,
}

impl PluginInstance for StopProbePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PROBE_PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![PROBE_SERVICE.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(PROBE_SERVICE)?;
            let _ = ctx.subscribe(topics::AGENT_CANCELLED)?;
            let _ = ctx.subscribe(topics::AGENT_DONE)?;
            let reg = RegisterToolReq {
                plugin_id: PROBE_PLUGIN_ID.to_owned(),
                service: PROBE_SERVICE.to_owned(),
                def: ToolDef {
                    name: BLOCKING_TOOL.to_owned(),
                    description: "blocks until released by test".to_owned(),
                    parameters: json!({ "type": "object" }),
                },
            };
            ctx.call_service(services::TOOLS, "register_tool", Payload::json(&reg)?)
                .await?;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async { Ok(()) })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            if method != "invoke_tool" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            state.tool_entered.store(true, Ordering::SeqCst);
            state.entered_notify.notify_waiters();
            state.wait_tool_released().await;
            state.tool_finished.store(true, Ordering::SeqCst);
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: "released".to_owned(),
                output: "released".to_owned(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            })
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let value: Value = data.parse_json().unwrap_or(Value::Null);
            match topic {
                topics::AGENT_CANCELLED => state.cancelled_events.lock().unwrap().push(value),
                topics::AGENT_DONE => state.done_events.lock().unwrap().push(value),
                _ => {}
            }
            Ok(())
        })
    }
}

fn write_fake_acp_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake-vibe-acp.py");
    fs::write(&script, FAKE_ACP_SCRIPT).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

async fn setup_room_stop_session(host: &DynachoHost, session_id: &str) {
    let acct = UpsertAccountReq {
        id: "vibe_stop_test".to_owned(),
        provider_id: "mistral-vibe".to_owned(),
        label: "Vibe Stop Test".to_owned(),
        identity: "vibe@test".to_owned(),
        state: AccountState::Active,
        reason: None,
    };
    host.kernel
        .call_service(ACCOUNTS_SERVICE, UPSERT_ACCOUNT, Payload::json(&acct).unwrap())
        .await
        .unwrap();
    for (method, runtime_id) in [("set_thread_runtime", "local"), ("set_thread_sandbox", "local")] {
        host.kernel
            .call_service(
                services::RUNTIMES,
                method,
                Payload::json(&json!({ "session_id": session_id, "runtime_id": runtime_id }))
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    let sel = KvPutReq {
        namespace: "dyna_ui_state".to_owned(),
        key: "selection".to_owned(),
        value: json!({ "active_room_id": "rm_stop", "active_session_id": session_id }),
    };
    host.kernel
        .call_service(services::STORAGE, "kv_put", Payload::json(&sel).unwrap())
        .await
        .unwrap();
}

fn spawn_vibe_turn(kernel: nacho_kernel::Kernel, session_id: &str) -> tokio::task::JoinHandle<TurnRes> {
    let sid = session_id.to_owned();
    tokio::spawn(async move {
        let req = RunTurnReq {
            session_id: sid,
            prompt: "call blocking tool".to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            model_config: ModelConfig {
                provider: "mistral-vibe".to_owned(),
                model: "devstral".to_owned(),
                account_id: None,
                api_key: None,
                base_url: None,
                max_tokens: None,
                reasoning_effort: None,
            },
            max_steps: 12,
            step_budget: None,
            supports_vision: None,
            context_window: None,
        };
        kernel
            .call_service(services::RUNTIMES, "run_turn", Payload::json(&req).unwrap())
            .await
            .unwrap()
            .parse_json::<TurnRes>()
            .unwrap()
    })
}

async fn invoke_room_stop(host: &DynachoHost) {
    let stop_req = json!({
        "surface_id": "dyna.rooms.session-composer",
        "plugin_id": dyna_rooms_ui::ID,
        "service": dyna_rooms_ui::SERVICE,
        "action_id": "rooms.stop_turn",
        "payload": Value::Null,
    });
    let stop_res: UiActionRes = host
        .kernel
        .call_service(
            dyna_rooms_ui::SERVICE,
            "ui_action",
            Payload::json(&stop_req).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(stop_res.ok, "{:?}", stop_res.message);
}

async fn assert_cancelled_recorded(host: &DynachoHost, probe: &StopProbeState, sid: &str, turn_id: u64) {
    let cancelled = probe.cancelled_events.lock().unwrap().clone();
    assert_eq!(cancelled.len(), 1, "expected one agent.cancelled: {cancelled:?}");
    assert_eq!(cancelled[0]["session_id"], sid);
    assert_eq!(cancelled[0]["turn_id"], turn_id);
    assert_eq!(cancelled[0]["answer"], "Stopped.");

    let done = probe.done_events.lock().unwrap().clone();
    assert_eq!(done.len(), 1, "expected one agent.done: {done:?}");
    assert_eq!(done[0]["session_id"], sid);
    assert_eq!(done[0]["turn_id"], turn_id);

    let req = GetEventsReq {
        session_id: sid.to_owned(),
        after_seq: 0,
        limit: Some(100),
    };
    let events: GetEventsRes = host
        .kernel
        .call_service(services::SESSION, "get_events", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        events
            .events
            .iter()
            .any(|e| e.kind == "cancelled" && e.payload["turn_id"] == turn_id),
        "expected cancelled session event for turn_id {turn_id}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn room_stop_emits_single_agent_cancelled_without_waiting_for_blocked_mcp_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mut plugins = PluginsConfig::default();
    plugins.agent_cli.data_dir = Some(dir.path().join("agent-cli"));
    plugins.agent_cli.vibe_binary = Some(write_fake_acp_script(dir.path()));

    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    host.kernel
        .register_plugin(Arc::new(DynaRoomsUiNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    let probe = StopProbeState::new();
    host.kernel
        .register_plugin(
            Arc::new(StopProbePlugin {
                state: Arc::clone(&probe),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();

    let sid = "ses_room_stop";
    setup_room_stop_session(&host, sid).await;
    let turn_task = spawn_vibe_turn(host.kernel.clone(), sid);

    tokio::time::timeout(Duration::from_secs(10), probe.wait_tool_entered())
        .await
        .expect("fake ACP should invoke blocking MCP tool");
    invoke_room_stop(&host).await;

    let turn = tokio::time::timeout(Duration::from_secs(5), turn_task)
        .await
        .expect("room Stop must settle without waiting for blocked MCP tool")
        .unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert!(
        !probe.tool_finished.load(Ordering::SeqCst),
        "blocked MCP tool invocation should still be in-flight when room Stop settles"
    );
    assert_cancelled_recorded(&host, &probe, sid, turn.turn_id).await;

    probe.release_tool();
    host.shutdown().await;
}
