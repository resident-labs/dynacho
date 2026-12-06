use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsReq, Response as WsResp};
use dyna_session_contracts::{
    AcpToolAdmission, AcpToolSelection, CodemodeAdmission, TOPIC_ACP_TOOL_ADMISSION,
    TOPIC_CODEMODE_ADMISSION,
};
use nacho_contracts::agent::{ResumeReq, RunTurnReq};
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, SetThreadRuntimeReq, ThreadRuntimeRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use super::*;

const WORKER_URL: &str = "https://cf-compute.example.test";
const HTTP_PLUGIN_ID: &str = "nacho.host.http-local";
const CF_COMPUTE_SVC: &str = "service.compute.cloudflare";

struct AdmissionComputeProvider {
    id: &'static str,
    plugin_id: &'static str,
    service: &'static str,
    capabilities: Vec<ComputeCapability>,
}

impl PluginInstance for AdmissionComputeProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.plugin_id.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![self.service.to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(self.service)?;
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: self.id.to_owned(),
                    plugin_id: self.plugin_id.to_owned(),
                    service: self.service.to_owned(),
                    label: "Admission Box".to_owned(),
                    description: "Container compute for narrow admission test".to_owned(),
                    tier: ComputeTier::Container,
                    priority: 100,
                    admission: ProviderAdmission::Open,
                    capabilities: self.capabilities.clone(),
                    status_detail: None,
                },
            };
            ctx.call_service(services::COMPUTE, "register", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match method {
                "capacity" => Payload::json(&ComputeCapacityRes {
                    admission: ProviderAdmission::Open,
                    available_slots: Some(4),
                    active_sessions: 0,
                }),
                "ensure" => {
                    let req: ComputeEnsureReq = input.parse_json()?;
                    Payload::json(&ComputeEnsureRes {
                        session_id: req.session_id,
                        provider_id: self.id.to_owned(),
                        service: self.service.to_owned(),
                        tier: ComputeTier::Container,
                        generation: Some("gen-adm".to_owned()),
                        capabilities: self.capabilities.clone(),
                        detail: None,
                    })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[derive(Default)]
struct MockCfExportHttp {
    export_bodies: Mutex<Vec<Value>>,
    status_calls: Mutex<usize>,
    shell_exec_calls: Mutex<usize>,
    drift_on_second_export: AtomicBool,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl MockCfExportHttp {
    fn handle_export(&self, body: &Value) -> (u16, Value) {
        let mut exports = self.export_bodies.lock().unwrap();
        exports.push(body.clone());
        let index = exports.len();
        drop(exports);
        if index == 2 && self.drift_on_second_export.load(Ordering::SeqCst) {
            return (
                409,
                json!({
                    "error": "sandbox_generation_changed",
                    "message": "sandbox generation changed mid-batch",
                }),
            );
        }
        let path = body["path"].as_str().unwrap();
        let raw = if let Some(bytes) = self.files.lock().unwrap().get(path).cloned() {
            bytes
        } else {
            match path {
                "notes/a.txt" => b"alpha-content".to_vec(),
                "notes/b.txt" => b"beta-content".to_vec(),
                other => panic!("unexpected export path {other}"),
            }
        };
        (
            200,
            json!({
                "bytes_base64": STANDARD.encode(&raw),
                "size_bytes": raw.len(),
                "generation": "gen-cold",
                "workspace_id": "ws-cold",
            }),
        )
    }

    fn handle_request(&self, req: &HttpRequest, body: &Value) -> (u16, Value) {
        if req.url.ends_with("/exec") {
            *self.shell_exec_calls.lock().unwrap() += 1;
            panic!("unexpected shell exec call during cold JS test: {}", req.url);
        }
        if req.url.ends_with("/capacity") {
            return (
                200,
                json!({
                    "admission": "open",
                    "available_slots": 4,
                    "active_sessions": 0,
                }),
            );
        }
        if req.url.ends_with("/status") {
            *self.status_calls.lock().unwrap() += 1;
            let sid = body["session_id"].as_str().unwrap_or_default();
            return (
                200,
                json!({
                    "session_id": sid,
                    "state": "awake",
                    "generation": "gen-cold",
                    "workspace_id": "ws-cold",
                }),
            );
        }
        if req.url.ends_with("/ensure") {
            let sid = body["session_id"].as_str().unwrap_or_default();
            return (
                200,
                json!({
                    "session_id": sid,
                    "provider_id": "cf-container",
                    "service": CF_COMPUTE_SVC,
                    "tier": "container",
                    "capabilities": ["workspace_files", "shell", "code_exec", "exec_stream"],
                    "detail": "ready",
                }),
            );
        }
        if req.url.ends_with("/export") {
            return self.handle_export(body);
        }
        if req.url.ends_with("/inventory") {
            return (200, json!({ "active_instances": 0, "resources": [] }));
        }
        panic!("unexpected HTTP URL {}", req.url);
    }
}

impl PluginInstance for MockCfExportHttp {
    fn describe(&self) -> Manifest {
        Manifest {
            id: HTTP_PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::HTTP.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::HTTP)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(method, "request");
            let req: HttpRequest = input.parse_json()?;
            let body: Value = req
                .body
                .as_deref()
                .map_or(Value::Null, |raw| serde_json::from_str(raw).unwrap());
            let (status, resp) = self.handle_request(&req, &body);
            Payload::json(&HttpResponse {
                status,
                headers: Default::default(),
                body: resp.to_string(),
            })
        })
    }
}

async fn create_room_session(host: &DynachoHost, name: &str) -> (String, String) {
    let router = build_router(host, Some("top-secret".to_owned()));
    create_smoke_profile(&router).await;
    let (status, room) = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({ "name": name, "root_profile": "smoke" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{room}");
    let room_id = room["room"]["id"].as_str().unwrap().to_owned();
    let session_id = room["root_session"]["id"].as_str().unwrap().to_owned();
    (room_id, session_id)
}

async fn probe_codemode_admission(host: &DynachoHost, sid: &str) -> Option<String> {
    let probe = CodemodeAdmission {
        session_id: sid.to_owned(),
        direct_tool: None,
    };
    let out: CodemodeAdmission = host
        .kernel
        .emit(TOPIC_CODEMODE_ADMISSION, Payload::json(&probe).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    out.direct_tool
}

async fn register_admission_provider(
    host: &DynachoHost,
    id: &'static str,
    plugin_id: &'static str,
    service: &'static str,
    capabilities: &[ComputeCapability],
) {
    let provider = Arc::new(AdmissionComputeProvider {
        id,
        plugin_id,
        service,
        capabilities: capabilities.to_vec(),
    });
    host.kernel
        .register_plugin(provider, Payload::empty())
        .await
        .unwrap();
}

#[tokio::test]
async fn jobs_rooms_acp_narrow_admission_requires_exec_stream_capability() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let (_, sid) = create_room_session(&host, "narrow-admission").await;
    assert_eq!(probe_codemode_admission(&host, &sid).await, None);

    let acp_probe = AcpToolAdmission {
        session_id: sid.clone(),
        loop_turn_id: 1,
        route_provider: "mock".to_owned(),
        route_model: "mock".to_owned(),
        account_id: None,
        selection: AcpToolSelection::Unresolved,
    };
    let acp_err = host
        .kernel
        .emit(TOPIC_ACP_TOOL_ADMISSION, Payload::json(&acp_probe).unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(&acp_err, KernelError::Plugin { code, .. } if code == "acp_admission_mismatch"),
        "expected acp_admission_mismatch, got {acp_err:?}"
    );

    let base_caps = [
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
    ];
    register_admission_provider(
        &host,
        "no-stream-box",
        "test.admission-no-stream",
        "service.test_admission_no_stream",
        &base_caps,
    )
    .await;
    assert_eq!(probe_codemode_admission(&host, &sid).await, None);
    let unreg = Payload::json(&json!({ "id": "no-stream-box" })).unwrap();
    host.kernel
        .call_service(services::COMPUTE, "unregister", unreg)
        .await
        .unwrap();

    let stream_caps = [
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::ExecStream,
    ];
    register_admission_provider(
        &host,
        "stream-box",
        "test.admission-with-stream",
        "service.test_admission_with_stream",
        &stream_caps,
    )
    .await;
    assert_eq!(
        probe_codemode_admission(&host, &sid).await.as_deref(),
        Some("code_exec")
    );
    host.shutdown().await;
}

async fn configure_cf_compute_provider(host: &DynachoHost, http: Arc<MockCfExportHttp>) {
    configure_cf_compute_provider_at(host, http, WORKER_URL).await;
}

async fn configure_cf_compute_provider_at(
    host: &DynachoHost,
    http: Arc<MockCfExportHttp>,
    worker_url: &str,
) {
    host.kernel
        .reload_plugin(HTTP_PLUGIN_ID, http as Arc<dyn PluginInstance>, None)
        .await
        .unwrap();
    let cfg_req = KvPutReq {
        namespace: "runtime_cf".to_owned(),
        key: "config".to_owned(),
        value: json!({
            "account": "acct-test",
            "worker_url": worker_url,
            "api_token": "tok-test",
        }),
    };
    host.kernel
        .call_service(services::STORAGE, "kv_put", Payload::json(&cfg_req).unwrap())
        .await
        .unwrap();
    let reg = RegisterComputeProviderReq {
        provider: ComputeProvider {
            id: "cf-container".to_owned(),
            plugin_id: "nacho.runtime.cloudflare".to_owned(),
            service: CF_COMPUTE_SVC.to_owned(),
            label: "Cloudflare Container".to_owned(),
            description: "Cloudflare container compute".to_owned(),
            tier: ComputeTier::Container,
            priority: 100,
            admission: ProviderAdmission::Open,
            capabilities: vec![
                ComputeCapability::WorkspaceFiles,
                ComputeCapability::Shell,
                ComputeCapability::CodeExec,
                ComputeCapability::ExecStream,
            ],
            status_detail: None,
        },
    };
    host.kernel
        .call_service(services::COMPUTE, "register", Payload::json(&reg).unwrap())
        .await
        .unwrap();
}

async fn ensure_cold_cf_session(host: &DynachoHost, sid: &str) {
    let ensured: ComputeEnsureRes = host
        .kernel
        .call_service(
            services::COMPUTE,
            "ensure",
            Payload::json(&ComputeEnsureReq {
                session_id: sid.to_owned(),
                required_capabilities: vec![ComputeCapability::WorkspaceFiles],
                min_tier: Some(ComputeTier::Container),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(ensured.generation.is_none());
}

#[tokio::test]
async fn mounted_post_paths_cold_start_transfers_two_files_without_pin_generation() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    configure_cf_compute_provider(&host, Arc::clone(&http)).await;
    let (_, sid) = create_room_session(&host, "post-paths-cold").await;
    ensure_cold_cf_session(&host, &sid).await;

    let invoke_req = InvokeToolReq {
        session_id: sid.clone(),
        tool_name: "post".to_owned(),
        arguments: json!({
            "text": "Attaching two files from cold start",
            "paths": ["notes/a.txt", "notes/b.txt"],
        }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = host
        .kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&invoke_req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res.ok, "{res:?}");

    let exports = http.export_bodies.lock().unwrap().clone();
    assert_eq!(exports.len(), 2, "{exports:?}");
    for (body, path) in exports.iter().zip(["notes/a.txt", "notes/b.txt"]) {
        assert_eq!(body["path"], path);
        assert_eq!(body["expected_generation"], "gen-cold");
        assert_eq!(body["expected_workspace_id"], "ws-cold");
    }
    host.shutdown().await;
}

#[tokio::test]
async fn mounted_post_paths_rejects_mid_batch_generation_drift() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    http.drift_on_second_export.store(true, Ordering::SeqCst);
    configure_cf_compute_provider(&host, Arc::clone(&http)).await;
    let (_, sid) = create_room_session(&host, "post-paths-drift").await;
    ensure_cold_cf_session(&host, &sid).await;

    let invoke_req = InvokeToolReq {
        session_id: sid.clone(),
        tool_name: "post".to_owned(),
        arguments: json!({
            "text": "Attaching with mid-batch drift",
            "paths": ["notes/a.txt", "notes/b.txt"],
        }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = host
        .kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&invoke_req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(!res.ok, "{res:?}");
    assert!(
        res.summary.contains("sandbox_generation_changed"),
        "expected sandbox_generation_changed, got {res:?}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn strict_dispatch_refuses_runtime_mismatch_on_run_turn_and_resume() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let sid = "s_strict_dispatch";
    host.kernel
        .call_service(
            services::RUNTIMES,
            "set_thread_runtime",
            Payload::json(&SetThreadRuntimeReq {
                session_id: sid.to_owned(),
                runtime_id: "local".to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let run_req = RunTurnReq {
        session_id: sid.to_owned(),
        prompt: "hello".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: ModelConfig {
            provider: "mock".to_owned(),
            model: "mock".to_owned(),
            api_key: None,
            base_url: None,
            max_tokens: None,
            account_id: None,
            reasoning_effort: None,
        },
        max_steps: 4,
        step_budget: None,
        supports_vision: None,
        context_window: None,
        expected_runtime_id: Some("other-runtime".to_owned()),
    };
    let run_err = host
        .kernel
        .call_service(services::RUNTIMES, "run_turn", Payload::json(&run_req).unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(&run_err, KernelError::Plugin { code, .. } if code == "runtime_assignment_mismatch"),
        "expected runtime_assignment_mismatch on run_turn, got {run_err:?}"
    );

    let resume_req = ResumeReq {
        session_id: sid.to_owned(),
        step_budget: None,
        expected_runtime_id: Some("other-runtime".to_owned()),
    };
    let resume_err = host
        .kernel
        .call_service(services::RUNTIMES, "resume", Payload::json(&resume_req).unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(&resume_err, KernelError::Plugin { code, .. } if code == "runtime_assignment_mismatch"),
        "expected runtime_assignment_mismatch on resume, got {resume_err:?}"
    );
    host.shutdown().await;
}

async fn seed_legacy_runtimes_on_disk(config: &ResolvedConfig) {
    let first = DynachoHost::boot(config).await.unwrap();
    for (ns, key, val) in [
        ("runtimes", "default", json!("incus")),
        ("runtime_threads", "s_legacy_podman", json!("podman")),
        ("runtime_threads", "s_legacy_cf", json!("cloudflare")),
    ] {
        first
            .kernel
            .call_service(
                services::STORAGE,
                "kv_put",
                Payload::json(&KvPutReq {
                    namespace: ns.to_owned(),
                    key: key.to_owned(),
                    value: val,
                })
                .unwrap(),
            )
            .await
            .unwrap();
    }
    first.shutdown().await;
}

#[tokio::test]
async fn boot_migrates_legacy_runtimes_to_local_and_cf_refresh_never_registers_turn_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    seed_legacy_runtimes_on_disk(&config).await;

    let host = DynachoHost::boot(&config).await.unwrap();
    let listed: ListRuntimesRes = host
        .kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let ids: BTreeSet<String> = listed.runtimes.into_iter().map(|rt| rt.id).collect();
    assert_eq!(ids, BTreeSet::from(["local".to_owned()]));
    assert_eq!(listed.default_runtime_id, "local");

    for sid in ["s_legacy_podman", "s_legacy_cf"] {
        let rt: ThreadRuntimeRes = host
            .kernel
            .call_service(
                services::RUNTIMES,
                "get_thread_runtime",
                Payload::json(&GetThreadRuntimeReq {
                    session_id: sid.to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(rt.assigned_runtime_id.as_deref(), Some("local"), "{sid}");
    }

    let http = Arc::new(MockCfExportHttp::default());
    configure_cf_compute_provider(&host, http).await;
    let _: Value = host
        .kernel
        .call_service("service.runtime.cloudflare", "refresh_deployments", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let after: ListRuntimesRes = host
        .kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let after_ids: BTreeSet<String> = after.runtimes.into_iter().map(|rt| rt.id).collect();
    assert_eq!(after_ids, BTreeSet::from(["local".to_owned()]));
    assert_eq!(after.default_runtime_id, "local");
    host.shutdown().await;
}

async fn spawn_cold_js_ws_server(
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(tcp, |req: &WsReq, mut resp: WsResp| {
            let expected = req
                .headers()
                .get("x-nacho-expected-generation")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            assert_eq!(expected, "gen-cold");
            resp.headers_mut().insert(
                "x-nacho-sandbox-generation",
                expected.parse().unwrap(),
            );
            Ok(resp)
        })
        .await
        .unwrap();
        let _start = ws.next().await.unwrap().unwrap();
        let prepared = {
            let mut map = files.lock().unwrap();
            let input = String::from_utf8(map["input/brief.txt"].clone()).unwrap();
            map.insert("out/summary.txt".to_owned(), format!("summary:{input}").into_bytes());
            map.insert("out/details.txt".to_owned(), format!("details:{input}").into_bytes());
            input
        };
        let tool_req = json!({
            "type": "tool_req",
            "id": "req-post",
            "method": "tools/call",
            "params": {
                "name": "post",
                "arguments": {
                    "text": format!("Posted from cold JS ({prepared})"),
                    "paths": ["out/summary.txt", "out/details.txt"],
                }
            }
        });
        ws.send(Message::Text(tool_req.to_string().into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        let reply_json: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        let stdout = json!({ "type": "stdout", "chunk": "cold-js-ok\n" });
        ws.send(Message::Text(stdout.to_string().into())).await.unwrap();
        let exit = json!({ "type": "exit", "code": 0 });
        ws.send(Message::Text(exit.to_string().into())).await.unwrap();
        reply_json
    });
    (addr, task)
}

#[tokio::test]
async fn cold_first_js_code_exec_reads_workspace_file_and_posts_outputs_without_shell_warmup() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    http.files
        .lock()
        .unwrap()
        .insert("input/brief.txt".to_owned(), b"prepared-input".to_vec());
    let (addr, ws_task) = spawn_cold_js_ws_server(Arc::clone(&http.files)).await;
    let worker_url = format!("http://127.0.0.1:{}", addr.port());
    configure_cf_compute_provider_at(&host, Arc::clone(&http), &worker_url).await;
    let (_, sid) = create_room_session(&host, "cold-first-js").await;

    let invoke_req = InvokeToolReq {
        session_id: sid,
        tool_name: "code_exec".to_owned(),
        arguments: json!({
            "language": "js",
            "description": "read prepared file and post outputs",
            "code": "const raw = await read_file('input/brief.txt'); await write_file('out/summary.txt', raw); await tools.post({ text: 'ok', paths: ['out/summary.txt', 'out/details.txt'] });",
        }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = host
        .kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&invoke_req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res.ok, "{res:?}");
    assert!(res.output.contains("cold-js-ok"), "{res:?}");

    let tool_res = ws_task.await.unwrap();
    assert_eq!(tool_res["id"], "req-post");
    assert!(tool_res.get("error").is_none(), "{tool_res:?}");
    assert_eq!(tool_res["result"]["ok"], true, "{tool_res:?}");
    assert_eq!(*http.shell_exec_calls.lock().unwrap(), 0);

    let exports = http.export_bodies.lock().unwrap().clone();
    assert_eq!(exports.len(), 2, "{exports:?}");
    for (body, path) in exports.iter().zip(["out/summary.txt", "out/details.txt"]) {
        assert_eq!(body["path"], path);
        assert_eq!(body["expected_generation"], "gen-cold");
        assert_eq!(body["expected_workspace_id"], "ws-cold");
    }
    host.shutdown().await;
}
