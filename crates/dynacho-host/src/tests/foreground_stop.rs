use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dyna_jobs::manifest::{NAMESPACE, TOPIC_POLL, job_key};
use dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ToolCall};
use nacho_contracts::services;
use nacho_contracts::session::GetEventsRes;
use nacho_contracts::storage::KvGetRes;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{DynachoHost, PluginsConfig};

mod background_reply;

const MOCK_ID: &str = "test.foreground-stop";
const MODEL: &str = "service.test_foreground_stop_model";
const SANDBOX: &str = "service.test_foreground_stop_sandbox";
const RUNTIME: &str = "foreground-stop-sandbox";
const ROOMS: &str = "service.dyna_rooms";
const ROOM: &str = "foreground-stop";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct StopFixture {
    dir: OnceLock<String>,
    waiting: Notify,
    polled: Notify,
    stop_probes: AtomicUsize,
    model_calls: AtomicUsize,
    background: bool,
    finished: AtomicBool,
    settled: Notify,
}

impl StopFixture {
    async fn shell(&self, req: InvokeToolReq) -> Result<Payload, KernelError> {
        assert_eq!(req.tool_name, "run_command");
        let command = req.arguments["command"].as_str().unwrap();
        let mut exit_code = 0;
        let output = if command.contains("setsid sh -c") {
            let dir = command
                .strip_prefix("d='")
                .unwrap()
                .split('\'')
                .next()
                .unwrap();
            self.dir.set(dir.to_owned()).unwrap();
            if !self.background {
                assert!(command.contains("inline-tail.XXXXXX"), "{command}");
                self.waiting.notify_one();
                return pending().await;
            }
            ""
        } else {
            assert!(command.contains(self.dir.get().unwrap()), "{command}");
            if self.background {
                if command.starts_with("timeout ") {
                    exit_code = 124;
                    ""
                } else if command.starts_with("tail -c ") {
                    "c2hlbGwgcmVzdWx0Cg=="
                } else if command.contains("kill -KILL \"-$pid\"") {
                    self.stop_probes.fetch_add(1, Ordering::SeqCst);
                    "gone"
                } else if self.finished.load(Ordering::SeqCst) {
                    "exit 0"
                } else {
                    "alive"
                }
            } else {
                assert!(command.contains("kill -KILL \"-$pid\""), "{command}");
                self.stop_probes.fetch_add(1, Ordering::SeqCst);
                "gone"
            }
        };
        Payload::json(&InvokeToolRes {
            ok: true,
            summary: String::new(),
            output: output.to_owned(),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            run_id: None,
            images: Vec::new(),
            exit_code: Some(exit_code),
        })
    }
}

impl PluginInstance for StopFixture {
    fn describe(&self) -> Manifest {
        Manifest {
            id: MOCK_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MODEL.to_owned(), SANDBOX.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MODEL)?;
            ctx.provide_service(SANDBOX)?;
            ctx.subscribe(TOPIC_POLL)?;
            if self.background {
                ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
            }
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
            match (service, method) {
                (MODEL, "complete") => {
                    let req: CompleteReq = input.parse_json()?;
                    assert!(req.tools.iter().any(|tool| tool.name == "run_command"));
                    let call = self.model_calls.fetch_add(1, Ordering::SeqCst);
                    if self.background && call > 0 {
                        let cancelled = self.stop_probes.load(Ordering::SeqCst) > 0;
                        return background_reply::model_answer(call, &req, cancelled);
                    }
                    assert_eq!(call, 0);
                    Payload::json(&CompleteRes {
                        content: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "foreground-command".to_owned(),
                            name: "run_command".to_owned(),
                            arguments: json!({
                                "command": "printf 'must not finish'", "description": "Hold command in foreground"
                            })
                            .to_string(),
                        }],
                        finish_reason: "tool_calls".to_owned(),
                        usage: None,
                    })
                }
                (SANDBOX, "capacity") => Payload::json(&ComputeCapacityRes {
                    admission: ProviderAdmission::Open,
                    available_slots: Some(4),
                    active_sessions: 0,
                }),
                (SANDBOX, "ensure") => {
                    let req: ComputeEnsureReq = input.parse_json()?;
                    Payload::json(&ComputeEnsureRes {
                        session_id: req.session_id,
                        provider_id: RUNTIME.to_owned(),
                        service: SANDBOX.to_owned(),
                        tier: ComputeTier::Container,
                        generation: Some("gen-stop".to_owned()),
                        workspace_id: Some("ws-stop".to_owned()),
                        capabilities: vec![
                            ComputeCapability::WorkspaceFiles,
                            ComputeCapability::Shell,
                            ComputeCapability::CodeExec,
                            ComputeCapability::ExecStream,
                        ],
                        detail: None,
                    })
                }
                (SANDBOX, "invoke_tool") => self.shell(input.parse_json()?).await,
                _ => panic!("unexpected fixture call {service}/{method}"),
            }
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_SESSION_TURN_SETTLED {
                self.settled.notify_one();
                return Ok(());
            }
            assert_eq!(topic, TOPIC_POLL);
            let data: Value = data.parse_json()?;
            let id = data["job_id"].as_str().unwrap();
            assert!(self.dir.get().unwrap().ends_with(&format!("/{id}")));
            self.polled.notify_one();
            Ok(())
        })
    }
}

async fn call<T: DeserializeOwned>(kernel: &Kernel, service: &str, method: &str, body: Value) -> T {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|err| panic!("{service}/{method}: {err}"))
        .parse_json()
        .unwrap_or_else(|err| panic!("{service}/{method} response: {err}"))
}

fn test_sandbox_provider() -> ComputeProvider {
    ComputeProvider {
        id: RUNTIME.to_owned(),
        plugin_id: MOCK_ID.to_owned(),
        service: SANDBOX.to_owned(),
        label: "Test sandbox".to_owned(),
        description: "Held sandbox".to_owned(),
        tier: ComputeTier::Container,
        priority: 100,
        admission: ProviderAdmission::Open,
        capabilities: vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::ExecStream,
        ],
        container_capabilities: None,
        status_detail: None,
    }
}

async fn setup(host: &DynachoHost, fixture: Arc<StopFixture>) -> String {
    let kernel = &host.kernel;
    kernel
        .register_plugin(fixture, Payload::empty())
        .await
        .unwrap();
    let _: Value = call(
        kernel,
        services::COMPUTE,
        "register",
        json!(RegisterComputeProviderReq {
            provider: test_sandbox_provider(),
        }),
    )
    .await;
    kernel
        .call_service(
            dyna_accounts_contracts::ACCOUNTS_SERVICE,
            dyna_accounts_contracts::REGISTER_PROVIDER,
            Payload::json(&json!({ "plugin_id": MOCK_ID, "provider": {
                "id": "mock", "name": "Mock", "icon": "", "service": MODEL
            }}))
            .unwrap(),
        )
        .await
        .unwrap();
    super::agent_cli_mount::upsert_account(host, "foreground-stop-account", "mock").await;
    let _: Value = call(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": { "name": "mock", "provider": "mock", "model": "mock", "codemode_only": false }
        }),
    )
    .await;
    let room: Value = call(
        kernel,
        ROOMS,
        "create_room",
        json!({ "id": ROOM, "name": ROOM, "root_profile": "mock" }),
    )
    .await;
    room["root_session"]["id"].as_str().unwrap().to_owned()
}

async fn job_row(kernel: &Kernel, id: &str) -> Value {
    let row: KvGetRes = call(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({
            "namespace": NAMESPACE, "key": job_key(id)
        }),
    )
    .await;
    row.value.unwrap()
}

async fn stop_while_waiting(kernel: &Kernel, fixture: &StopFixture, sid: &str) -> String {
    timeout(LIMIT, fixture.waiting.notified())
        .await
        .expect("the sandbox wait must begin before Stop");
    let (_, id) = fixture.dir.get().unwrap().rsplit_once('/').unwrap();
    let row = job_row(kernel, id).await;
    assert_eq!(row["session_id"], sid);
    assert_eq!(row["state"], "launching");
    assert_eq!(row["dir"].as_str(), fixture.dir.get().map(String::as_str));
    assert_eq!(row["background"], false);
    let _: Value = call(
        kernel,
        services::RUNTIMES,
        "cancel_turn",
        json!({ "session_id": sid }),
    )
    .await;
    timeout(LIMIT, fixture.polled.notified()).await.expect(
        "Stop must trigger the jobs stop probe while the foreground sandbox wait is still held",
    );
    assert_eq!(fixture.stop_probes.load(Ordering::SeqCst), 1);
    let row = job_row(kernel, id).await;
    assert_eq!(row["state"], "cancelled");
    assert_eq!(row["cause"], "cancelled");
    assert_eq!(row["background"], false);
    assert_eq!(row["woken"], false);
    id.to_owned()
}

#[tokio::test]
async fn runtime_stop_cancels_foreground_sandbox_job_without_waking_the_session() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let fixture = Arc::new(StopFixture::default());
    let sid = setup(&host, Arc::clone(&fixture)).await;
    let kernel = &host.kernel;
    let turn = call::<TurnRes>(
        kernel,
        services::RUNTIMES,
        "run_turn",
        json!({
            "session_id": sid, "prompt": "Run the held foreground command",
            "model_config": { "provider": MODEL, "model": "mock" }
        }),
    );
    let (id, turn) = timeout(LIMIT * 3, async {
        tokio::join!(stop_while_waiting(kernel, &fixture, &sid), turn)
    })
    .await
    .expect("Stop must settle both the foreground job and the turn");
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    let events: GetEventsRes = call(
        kernel,
        services::SESSION,
        "get_events",
        json!({ "session_id": sid }),
    )
    .await;
    let cancelled: Vec<_> = events
        .events
        .iter()
        .filter(|event| event.kind == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].payload["turn_id"], turn.turn_id);
    let feed: Value = call(kernel, ROOMS, "read_feed", json!({ "room_id": ROOM })).await;
    assert!(
        !feed.to_string().contains(&id),
        "unexpected job notice: {feed}"
    );
    host.shutdown().await;
}
