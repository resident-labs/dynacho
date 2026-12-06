use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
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
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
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
                    container_capabilities: None,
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
                        workspace_id: Some("ws-adm".to_owned()),
                        capabilities: self.capabilities.clone(),
                        detail: None,
                    })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct MockCfExportHttp {
    export_bodies: Mutex<Vec<Value>>,
    status_calls: Mutex<usize>,
    shell_exec_calls: Mutex<usize>,
    drift_on_second_export: AtomicBool,
    ensure_generation: Mutex<Option<String>>,
    live_generation: Mutex<String>,
    workspace_dir: Mutex<Option<PathBuf>>,
}

impl Default for MockCfExportHttp {
    fn default() -> Self {
        Self {
            export_bodies: Mutex::new(Vec::new()),
            status_calls: Mutex::new(0),
            shell_exec_calls: Mutex::new(0),
            drift_on_second_export: AtomicBool::new(false),
            ensure_generation: Mutex::new(None),
            live_generation: Mutex::new("gen-cold".to_owned()),
            workspace_dir: Mutex::new(None),
        }
    }
}

impl MockCfExportHttp {
    fn set_generation(&self, generation: &str) {
        *self.ensure_generation.lock().unwrap() = Some(generation.to_owned());
        *self.live_generation.lock().unwrap() = generation.to_owned();
    }

    fn current_generation(&self) -> String {
        self.live_generation.lock().unwrap().clone()
    }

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
        let raw = if let Some(dir) = self.workspace_dir.lock().unwrap().clone() {
            std::fs::read(dir.join(path)).unwrap_or_else(|e| panic!("missing exported file {path}: {e}"))
        } else {
            match path {
                "notes/a.txt" => b"alpha-content".to_vec(),
                "notes/b.txt" => b"beta-content".to_vec(),
                other => panic!("unexpected export path {other}"),
            }
        };
        let generation = self.current_generation();
        (
            200,
            json!({
                "bytes_base64": STANDARD.encode(&raw),
                "size_bytes": raw.len(),
                "generation": generation,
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
                    "generation": self.current_generation(),
                    "workspace_id": "ws-cold",
                }),
            );
        }
        if req.url.ends_with("/ensure") {
            let sid = body["session_id"].as_str().unwrap_or_default();
            let mut resp = json!({
                "session_id": sid,
                "provider_id": "cf-container",
                "service": CF_COMPUTE_SVC,
                "tier": "container",
                "capabilities": ["workspace_files", "shell", "code_exec", "exec_stream"],
                "detail": "ready",
            });
            if let Some(gen_id) = self.ensure_generation.lock().unwrap().clone() {
                resp["generation"] = json!(gen_id);
                resp["workspace_id"] = json!("ws-cold");
            }
            return (200, resp);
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
                ComputeCapability::CodeExecJs,
                ComputeCapability::ExecStream,
            ],
            container_capabilities: Some(vec![
                ComputeCapability::WorkspaceFiles,
                ComputeCapability::Shell,
                ComputeCapability::CodeExec,
                ComputeCapability::ExecStream,
            ]),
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
        matches!(&run_err, KernelError::Plugin { code, .. } if code == "runtime_not_allowed"),
        "expected runtime_not_allowed on run_turn, got {run_err:?}"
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
        matches!(&resume_err, KernelError::Plugin { code, .. } if code == "runtime_not_allowed"),
        "expected runtime_not_allowed on resume, got {resume_err:?}"
    );
    host.shutdown().await;
}

async fn kv_get_value(host: &DynachoHost, namespace: &str, key: &str) -> Value {
    host.kernel
        .call_service(
            services::STORAGE,
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: namespace.to_owned(),
                key: key.to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json::<KvGetRes>()
        .unwrap()
        .value
        .unwrap()
}

async fn seed_legacy_runtimes_on_disk(config: &ResolvedConfig) -> (String, String) {
    let first = DynachoHost::boot(config).await.unwrap();
    let (room_id, root_sid) = create_room_session(&first, "legacy-room").await;
    let room_key = format!("room:{room_id}");
    let mut meta = kv_get_value(&first, "dyna_rooms_meta", &room_key).await;
    meta["runtime"] = json!("incus");
    let mut tree = kv_get_value(&first, "dyna_rooms_tree", &room_key).await;
    tree["sessions"][&root_sid]["runtime"] = json!("cloudflare");

    for (ns, key, val) in [
        ("runtimes", "default", json!("incus")),
        ("runtime_threads", "s_legacy_podman", json!("podman")),
        ("runtime_threads", "s_legacy_cf", json!("cloudflare")),
        ("dyna_rooms_meta", room_key.as_str(), meta),
        ("dyna_rooms_tree", room_key.as_str(), tree),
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
    (room_id, root_sid)
}

async fn assert_legacy_room_migrated_and_starts_session(
    host: &DynachoHost,
    room_id: &str,
    root_sid: &str,
) {
    let started: Value = host
        .kernel
        .call_service(
            "service.dyna_rooms",
            "start_session",
            Payload::json(&json!({
                "room_id": room_id,
                "name": "post-migration-worker",
                "parent": root_sid,
                "profile": "smoke",
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let child_sid = started["session"]["id"].as_str().unwrap();
    let rt: ThreadRuntimeRes = host
        .kernel
        .call_service(
            services::RUNTIMES,
            "get_thread_runtime",
            Payload::json(&GetThreadRuntimeReq {
                session_id: child_sid.to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(rt.assigned_runtime_id.as_deref(), Some("local"));
}

async fn assert_only_local_runtime(host: &DynachoHost) {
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
    let (room_id, root_sid) = seed_legacy_runtimes_on_disk(&config).await;

    let host = DynachoHost::boot(&config).await.unwrap();
    assert_only_local_runtime(&host).await;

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
    assert_legacy_room_migrated_and_starts_session(&host, &room_id, &root_sid).await;

    let http = Arc::new(MockCfExportHttp::default());
    configure_cf_compute_provider(&host, http).await;
    host.kernel
        .unload("nacho.host.workspace-local")
        .await
        .unwrap();
    host.kernel
        .reload_plugin(
            "nacho.runtime.cloudflare",
            Arc::new(nacho_runtime_cloudflare::RuntimeCloudflareNativePlugin::new())
                as Arc<dyn PluginInstance>,
            None,
        )
        .await
        .unwrap();
    assert_only_local_runtime(&host).await;

    let _: Value = host
        .kernel
        .call_service("service.runtime.cloudflare", "refresh_deployments", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_only_local_runtime(&host).await;
    host.shutdown().await;
}

#[tokio::test]
async fn boot_enforces_local_allowlist_even_when_local_runtime_plugin_is_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    {
        let first = DynachoHost::boot(&config).await.unwrap();
        first
            .kernel
            .call_service(
                services::STORAGE,
                "kv_put",
                Payload::json(&KvPutReq {
                    namespace: "kernel".to_owned(),
                    key: "disabled_plugins".to_owned(),
                    value: json!(["nacho.runtime.local"]),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        first.shutdown().await;
    }

    let host = DynachoHost::boot(&config).await.unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    configure_cf_compute_provider(&host, http).await;
    host.kernel
        .unload("nacho.host.workspace-local")
        .await
        .unwrap();
    host.kernel
        .reload_plugin(
            "nacho.runtime.cloudflare",
            Arc::new(nacho_runtime_cloudflare::RuntimeCloudflareNativePlugin::new())
                as Arc<dyn PluginInstance>,
            None,
        )
        .await
        .unwrap();
    let _: Value = host
        .kernel
        .call_service("service.runtime.cloudflare", "refresh_deployments", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let listed: ListRuntimesRes = host
        .kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(
        listed.runtimes.is_empty(),
        "expected empty runtimes list when local runtime is disabled, got {listed:?}"
    );
    host.shutdown().await;
}

const NODE_WS_BRIDGE_JS: &str = r#"
const { spawn } = require('node:child_process');
const child = spawn('sh', ['-c', process.argv[1]], {
  stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
  env: { ...process.env, NACHO_TOOL_FD: '3' },
});
const emit = (obj) => process.stdout.write(JSON.stringify(obj) + '\n');
child.stdout.on('data', (d) => emit({ type: 'stdout', chunk: d.toString('utf8') }));
child.stderr.on('data', (d) => emit({ type: 'stderr', chunk: d.toString('utf8') }));
const ipc = child.stdio[3];
ipc.setEncoding('utf8');
let ipcBuf = '';
ipc.on('data', (chunk) => {
  ipcBuf += chunk;
  for (;;) {
    const nl = ipcBuf.indexOf('\n');
    if (nl === -1) break;
    const line = ipcBuf.slice(0, nl).trim();
    ipcBuf = ipcBuf.slice(nl + 1);
    if (line) process.stdout.write(line + '\n');
  }
});
process.stdin.setEncoding('utf8');
let inBuf = '';
process.stdin.on('data', (chunk) => {
  inBuf += chunk;
  for (;;) {
    const nl = inBuf.indexOf('\n');
    if (nl === -1) break;
    const line = inBuf.slice(0, nl).trim();
    inBuf = inBuf.slice(nl + 1);
    if (line) ipc.write(line + '\n');
  }
});
child.on('exit', (code) => {
  emit({ type: 'exit', code: code ?? 1 });
  process.exit(0);
});
"#;

async fn handle_real_js_ws_conn(
    tcp: tokio::net::TcpStream,
    workspace_dir: PathBuf,
    expected_gen: String,
) {
    let mut ws = accept_hdr_async(tcp, |req: &WsReq, mut resp: WsResp| {
        let header = req
            .headers()
            .get("x-nacho-expected-generation")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(header, expected_gen);
        resp.headers_mut()
            .insert("x-nacho-sandbox-generation", header.parse().unwrap());
        Ok(resp)
    })
    .await
    .unwrap();
    let start_msg = ws.next().await.unwrap().unwrap();
    let start: Value = serde_json::from_str(start_msg.to_text().unwrap()).unwrap();
    let command = start["command"].as_str().unwrap().to_owned();

    let mut child = Command::new("node")
        .args(["-e", NODE_WS_BRIDGE_JS, &command])
        .current_dir(&workspace_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child_in = child.stdin.take().unwrap();
    let mut child_out = BufReader::new(child.stdout.take().unwrap()).lines();

    loop {
        tokio::select! {
            line = child_out.next_line() => {
                let Some(line) = line.unwrap() else { break };
                ws.send(Message::Text(line.into())).await.unwrap();
            }
            msg = ws.next() => {
                let Some(Ok(msg)) = msg else { break };
                if let Message::Text(text) = msg {
                    child_in.write_all(text.as_bytes()).await.unwrap();
                    child_in.write_all(b"\n").await.unwrap();
                    child_in.flush().await.unwrap();
                } else if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        }
    }
    let _ = child.wait().await;
}

async fn spawn_real_js_ws_server(
    workspace_dir: PathBuf,
    http: Arc<MockCfExportHttp>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let gen_now = http.current_generation();
            handle_real_js_ws_conn(tcp, workspace_dir.clone(), gen_now).await;
        }
    });
    (addr, task)
}

async fn run_js_code_exec(host: &DynachoHost, sid: &str, code: &str) -> InvokeToolRes {
    let req = InvokeToolReq {
        session_id: sid.to_owned(),
        tool_name: "code_exec".to_owned(),
        arguments: json!({
            "language": "js",
            "description": "real js workspace read and post",
            "code": code,
        }),
        parent_call_id: None,
    };
    host.kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn cold_first_js_code_exec_reads_workspace_file_and_posts_outputs_without_shell_warmup() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join("input")).unwrap();
    std::fs::write(workspace.path().join("input/brief.txt"), "prepared-input").unwrap();

    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    *http.workspace_dir.lock().unwrap() = Some(workspace.path().to_path_buf());
    http.set_generation("gen-cold-1");

    let (addr, ws_task) =
        spawn_real_js_ws_server(workspace.path().to_path_buf(), Arc::clone(&http)).await;
    let worker_url = format!("http://127.0.0.1:{}", addr.port());
    configure_cf_compute_provider_at(&host, Arc::clone(&http), &worker_url).await;
    let (_, sid) = create_room_session(&host, "cold-first-js").await;

    let cold_js = r#"
        const raw = read_file('input/brief.txt');
        write_file('out/summary.txt', `summary:${raw}`);
        write_file('out/details.txt', `details:${raw}`);
        const posted = await tools.post({
            text: `Cold JS (${raw})`,
            paths: ['out/summary.txt', 'out/details.txt'],
        });
        if (!posted.ok) throw new Error(`cold post failed: ${JSON.stringify(posted)}`);
        return 'cold-js-ok';
    "#;
    let cold_res = run_js_code_exec(&host, &sid, cold_js).await;
    assert!(cold_res.ok, "{cold_res:?}");
    assert!(cold_res.output.contains("cold-js-ok"), "{cold_res:?}");

    http.set_generation("gen-wake-2");
    let wake_js = r#"
        const prev = read_file('out/summary.txt');
        write_file('out/wake-a.txt', `wakeA:${prev}`);
        write_file('out/wake-b.txt', `wakeB:${prev}`);
        const posted = await tools.post({
            text: `Wake JS (${prev})`,
            paths: ['out/wake-a.txt', 'out/wake-b.txt'],
        });
        if (!posted.ok) throw new Error(`wake post failed: ${JSON.stringify(posted)}`);
        return 'wake-js-ok';
    "#;
    let wake_res = run_js_code_exec(&host, &sid, wake_js).await;
    assert!(wake_res.ok, "{wake_res:?}");
    assert!(wake_res.output.contains("wake-js-ok"), "{wake_res:?}");

    ws_task.await.unwrap();
    assert_eq!(*http.shell_exec_calls.lock().unwrap(), 0);
    let exports = http.export_bodies.lock().unwrap().clone();
    assert_eq!(exports.len(), 4, "{exports:?}");
    for (body, (path, expected_gen)) in exports.iter().zip([
        ("out/summary.txt", "gen-cold-1"),
        ("out/details.txt", "gen-cold-1"),
        ("out/wake-a.txt", "gen-wake-2"),
        ("out/wake-b.txt", "gen-wake-2"),
    ]) {
        assert_eq!(body["path"], path);
        assert_eq!(body["expected_generation"], expected_gen);
        assert_eq!(body["expected_workspace_id"], "ws-cold");
    }
    host.shutdown().await;
}
