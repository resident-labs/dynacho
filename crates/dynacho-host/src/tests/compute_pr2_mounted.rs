use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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
use nacho_contracts::runtime::SetThreadRuntimeReq;
use nacho_contracts::services;
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use super::*;

const WORKER_URL: &str = "https://cf-compute.example.test";
const HTTP_PLUGIN_ID: &str = "nacho.host.http-local";
const CF_COMPUTE_SVC: &str = "service.compute.cloudflare";
const ADMISSION_COMPUTE_SVC: &str = "service.test_admission_compute";

struct AdmissionComputeProvider;

impl PluginInstance for AdmissionComputeProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.admission-compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![ADMISSION_COMPUTE_SVC.to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(ADMISSION_COMPUTE_SVC)?;
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: "test-admission-box".to_owned(),
                    plugin_id: "test.admission-compute".to_owned(),
                    service: ADMISSION_COMPUTE_SVC.to_owned(),
                    label: "Admission Box".to_owned(),
                    description: "Container compute for narrow admission test".to_owned(),
                    tier: ComputeTier::Container,
                    priority: 100,
                    admission: ProviderAdmission::Open,
                    capabilities: vec![
                        ComputeCapability::WorkspaceFiles,
                        ComputeCapability::Shell,
                        ComputeCapability::CodeExec,
                    ],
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
                        provider_id: "test-admission-box".to_owned(),
                        service: ADMISSION_COMPUTE_SVC.to_owned(),
                        tier: ComputeTier::Container,
                        generation: Some("gen-adm".to_owned()),
                        capabilities: vec![
                            ComputeCapability::WorkspaceFiles,
                            ComputeCapability::Shell,
                            ComputeCapability::CodeExec,
                        ],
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
            let resp = if req.url.ends_with("/capacity") {
                json!({
                    "admission": "open",
                    "available_slots": 4,
                    "active_sessions": 0,
                })
            } else if req.url.ends_with("/status") {
                *self.status_calls.lock().unwrap() += 1;
                let sid = body["session_id"].as_str().unwrap_or_default();
                json!({
                    "session_id": sid,
                    "state": "awake",
                    "generation": "gen-1",
                    "workspace_id": "ws-42",
                })
            } else if req.url.ends_with("/ensure") {
                let sid = body["session_id"].as_str().unwrap_or_default();
                json!({
                    "session_id": sid,
                    "provider_id": "cf-container",
                    "service": CF_COMPUTE_SVC,
                    "tier": "container",
                    "generation": "gen-1",
                    "workspace_id": "ws-42",
                    "capabilities": ["workspace_files", "shell", "code_exec"],
                    "detail": "ready",
                })
            } else if req.url.ends_with("/export") {
                self.export_bodies.lock().unwrap().push(body.clone());
                let path = body["path"].as_str().unwrap();
                let raw = match path {
                    "notes/a.txt" => b"alpha-content".as_slice(),
                    "notes/b.txt" => b"beta-content".as_slice(),
                    other => panic!("unexpected export path {other}"),
                };
                json!({
                    "bytes_base64": STANDARD.encode(raw),
                    "size_bytes": raw.len(),
                    "generation": "gen-1",
                    "workspace_id": "ws-42",
                })
            } else {
                panic!("unexpected HTTP URL {}", req.url);
            };
            Payload::json(&HttpResponse {
                status: 200,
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

#[tokio::test]
async fn jobs_rooms_acp_narrow_admission_requires_container_compute() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let (_, sid) = create_room_session(&host, "narrow-admission").await;

    let codemode_probe = CodemodeAdmission {
        session_id: sid.clone(),
        direct_tool: None,
    };
    let denied: CodemodeAdmission = host
        .kernel
        .emit(
            TOPIC_CODEMODE_ADMISSION,
            Payload::json(&codemode_probe).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(denied.direct_tool, None);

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

    host.kernel
        .register_plugin(Arc::new(AdmissionComputeProvider), Payload::empty())
        .await
        .unwrap();
    let admitted: CodemodeAdmission = host
        .kernel
        .emit(
            TOPIC_CODEMODE_ADMISSION,
            Payload::json(&codemode_probe).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(admitted.direct_tool.as_deref(), Some("code_exec"));
    host.shutdown().await;
}

async fn configure_cf_compute_provider(host: &DynachoHost, http: Arc<MockCfExportHttp>) {
    host.kernel
        .reload_plugin(HTTP_PLUGIN_ID, http as Arc<dyn PluginInstance>, None)
        .await
        .unwrap();
    let cfg_req = KvPutReq {
        namespace: "runtime_cf".to_owned(),
        key: "config".to_owned(),
        value: json!({
            "account": "acct-test",
            "worker_url": WORKER_URL,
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
            ],
            status_detail: None,
        },
    };
    host.kernel
        .call_service(services::COMPUTE, "register", Payload::json(&reg).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn mounted_post_paths_transfers_two_files_with_stable_identity() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let http = Arc::new(MockCfExportHttp::default());
    configure_cf_compute_provider(&host, Arc::clone(&http)).await;

    let (_, sid) = create_room_session(&host, "post-paths-transfer").await;
    host.kernel
        .call_service(
            services::COMPUTE,
            "ensure",
            Payload::json(&ComputeEnsureReq {
                session_id: sid.clone(),
                required_capabilities: vec![ComputeCapability::WorkspaceFiles],
                min_tier: Some(ComputeTier::Container),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let invoke_req = InvokeToolReq {
        session_id: sid.clone(),
        tool_name: "post".to_owned(),
        arguments: json!({
            "text": "Attaching two files",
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
        assert_eq!(body["expected_generation"], "gen-1");
        assert_eq!(body["expected_workspace_id"], "ws-42");
    }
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
