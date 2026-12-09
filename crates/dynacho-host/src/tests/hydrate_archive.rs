use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use dyna_jobs::DynaJobsNativePlugin;
use dyna_rooms::{
    CheckoutBinding, CheckoutBindingState, ComputeCheckoutProbeState, ComputeHydrateError,
    ComputeHydrateStatus, ComputeHydrateTransfer, DynaRoomsNativePlugin, HydrateComputeRepoReq,
    HydrateComputeRepoRes, HydrateFuture, NS_PUSH_BINDING, ProbeComputeRepoReq, RemoveComputeRepoReq, RemoveFuture,
    ProbeComputeRepoRes, ProbeFuture, push_binding_key,
};
use nacho_contracts::accounts::AccountCredentialRes;
use nacho_contracts::compute::{ComputeCapability, ComputeEnsureRes, ComputeTier};
use nacho_contracts::github::{GithubAuthMode, GithubStatusRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::InvokeToolReq;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use nacho_runtime_cloudflare::RuntimeCloudflareNativePlugin;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use url::Url;

use crate::compute_adapters::CloudflareComputeHydrate;
use crate::github_archive::{TarballFetchReq, open_tarball_stream, validate_redirect_url};

const COMMIT_1: &str = "1111111111111111111111111111111111111111";
const TREE_1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD_1: &str = "2222222222222222222222222222222222222222";
const COMMIT_2: &str = "3333333333333333333333333333333333333333";
const TREE_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEAD_2: &str = "4444444444444444444444444444444444444444";

type AuthSlot = Arc<Mutex<Option<Option<String>>>>;

async fn spawn_test_server(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, task)
}

fn record_auth(headers: &HeaderMap, slot: &AuthSlot) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    *slot.lock().unwrap() = Some(auth);
}

#[tokio::test]
async fn cross_host_archive_redirect_strips_authorization_header() {
    let seen_second: AuthSlot = Arc::new(Mutex::new(None));
    let slot2 = Arc::clone(&seen_second);
    let second_app = Router::new().route(
        "/download/archive.tar.gz",
        get(move |headers: HeaderMap| {
            let slot = Arc::clone(&slot2);
            async move {
                record_auth(&headers, &slot);
                (StatusCode::OK, b"fake-tar-gz-bytes".to_vec())
            }
        }),
    );
    let (second_addr, second_task) = spawn_test_server(second_app).await;

    let seen_first: AuthSlot = Arc::new(Mutex::new(None));
    let slot1 = Arc::clone(&seen_first);
    let redirect_target = format!("http://{second_addr}/download/archive.tar.gz?sig=secret_sig");
    let first_app = Router::new().route(
        "/repos/{owner}/{repo}/tarball/{sha}",
        get(move |headers: HeaderMap| {
            let slot = Arc::clone(&slot1);
            let target = redirect_target.clone();
            async move {
                record_auth(&headers, &slot);
                (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
            }
        }),
    );
    let (first_addr, first_task) = spawn_test_server(first_app).await;

    let api_base = format!("http://{first_addr}");
    let mut reader = open_tarball_stream(&TarballFetchReq {
        api_base: &api_base,
        owner: "resident-labs",
        repo: "dynacho",
        commit_sha: COMMIT_1,
        auth_scheme: "Bearer",
        token: "ghp_super_secret_token",
    })
    .await
    .unwrap();
    let mut body = Vec::new();
    reader.read_to_end(&mut body).await.unwrap();
    first_task.abort();
    second_task.abort();

    assert_eq!(body, b"fake-tar-gz-bytes");
    assert_eq!(
        *seen_first.lock().unwrap(),
        Some(Some("Bearer ghp_super_secret_token".to_owned()))
    );
    assert_eq!(*seen_second.lock().unwrap(), Some(None));
}

#[tokio::test]
async fn non_https_non_loopback_redirect_is_rejected_without_leaking_url() {
    let app = Router::new().route(
        "/repos/{owner}/{repo}/tarball/{sha}",
        get(|| async {
            (
                StatusCode::FOUND,
                [(
                    header::LOCATION,
                    "http://codeload.github.com/owner/repo/legacy.tar.gz?token=SIGNED_SECRET",
                )],
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let api_base = format!("http://{addr}");
    let err = open_tarball_stream(&TarballFetchReq {
        api_base: &api_base,
        owner: "owner",
        repo: "repo",
        commit_sha: COMMIT_1,
        auth_scheme: "Bearer",
        token: "ghp_secret",
    })
    .await
    .err()
    .unwrap();
    task.abort();

    assert_eq!(err.code, "insecure_redirect");
    assert!(!err.message.contains("SIGNED_SECRET"));
    assert!(!err.message.contains("ghp_secret"));
}

#[derive(Default)]
struct StubTransfer {
    probes: Mutex<VecDeque<ProbeComputeRepoRes>>,
    hydrates: Mutex<VecDeque<HydrateComputeRepoRes>>,
    hydrate_reqs: Mutex<Vec<HydrateComputeRepoReq>>,
    probe_reqs: Mutex<Vec<ProbeComputeRepoReq>>,
}

impl ComputeHydrateTransfer for StubTransfer {
    fn remove_repo<'a>(&'a self, _req: RemoveComputeRepoReq) -> RemoveFuture<'a> {
        Box::pin(async move { Ok(()) })
    }

    fn hydrate_repo<'a>(&'a self, req: HydrateComputeRepoReq) -> HydrateFuture<'a> {
        Box::pin(async move {
            self.hydrate_reqs.lock().unwrap().push(req);
            self.hydrates
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeHydrateError::new("no_reply", "missing stub hydrate"))
        })
    }

    fn probe_repo<'a>(&'a self, req: ProbeComputeRepoReq) -> ProbeFuture<'a> {
        Box::pin(async move {
            self.probe_reqs.lock().unwrap().push(req);
            self.probes
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ComputeHydrateError::new("no_reply", "missing stub probe"))
        })
    }
}

struct StubComputePlugin {
    generation: Mutex<String>,
    workspace_id: Mutex<String>,
    shell_calls: Mutex<usize>,
}

impl StubComputePlugin {
    fn new(generation: &str, workspace_id: &str) -> Self {
        Self {
            generation: Mutex::new(generation.to_owned()),
            workspace_id: Mutex::new(workspace_id.to_owned()),
            shell_calls: Mutex::new(0),
        }
    }

    fn set_identity(&self, generation: &str, workspace_id: &str) {
        *self.generation.lock().unwrap() = generation.to_owned();
        *self.workspace_id.lock().unwrap() = workspace_id.to_owned();
    }
}

impl PluginInstance for StubComputePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.stub.compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::COMPUTE.to_owned(), "service.test.box".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::COMPUTE)?;
            let _ = ctx.provide_service("service.test.box")?;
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
            let val: Value = input.parse_json().unwrap_or(Value::Null);
            if service == services::COMPUTE && method == "ensure" {
                let res = ComputeEnsureRes {
                    session_id: val["session_id"].as_str().unwrap_or_default().to_owned(),
                    provider_id: "cf-container".to_owned(),
                    service: "service.test.box".to_owned(),
                    tier: ComputeTier::Container,
                    generation: Some(self.generation.lock().unwrap().clone()),
                    workspace_id: Some(self.workspace_id.lock().unwrap().clone()),
                    capabilities: vec![ComputeCapability::Shell],
                    detail: None,
                };
                return Payload::json(&res);
            }
            if service == "service.test.box" && method == "invoke_tool" {
                *self.shell_calls.lock().unwrap() += 1;
                return Payload::json(&json!({
                    "ok": true,
                    "output": "0\nok\n",
                    "summary": "exit 0",
                    "exit_code": 0,
                }));
            }
            Payload::json(&json!({}))
        })
    }
}

struct StubGithubPlugin {
    branches: Mutex<BTreeMap<(String, String), (String, String)>>,
}

impl StubGithubPlugin {
    fn new() -> Self {
        let mut branches = BTreeMap::new();
        branches.insert(
            ("owner/repo".to_owned(), "main".to_owned()),
            (COMMIT_1.to_owned(), TREE_1.to_owned()),
        );
        Self {
            branches: Mutex::new(branches),
        }
    }
}

impl PluginInstance for StubGithubPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.stub.github".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::GITHUB.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::GITHUB)?;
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
            let val: Value = input.parse_json().unwrap_or(Value::Null);
            match method {
                "status" => Payload::json(&GithubStatusRes {
                    connected: true,
                    account: Some("aria".to_owned()),
                    auth_mode: Some(GithubAuthMode::Token),
                    app_id: None,
                    installation_id: None,
                    api_base: "https://api.github.com".to_owned(),
                }),
                "get_credential" => Payload::json(&AccountCredentialRes {
                    scheme: "Bearer".to_owned(),
                    token: "ghp_test".to_owned(),
                    allowed_hosts: vec!["api.github.com".to_owned()],
                    identity: Some("aria".to_owned()),
                }),
                "read_branch" => {
                    let repo = format!(
                        "{}/{}",
                        val["owner"].as_str().unwrap_or_default(),
                        val["repo"].as_str().unwrap_or_default()
                    )
                    .to_ascii_lowercase();
                    let branch = val["branch"].as_str().unwrap_or("main").to_owned();
                    if let Some((commit, tree)) =
                        self.branches.lock().unwrap().get(&(repo, branch.clone()))
                    {
                        Payload::json(&json!({
                            "exists": true,
                            "branch": branch,
                            "commit_sha": commit,
                            "tree_sha": tree,
                            "parents": [],
                        }))
                    } else {
                        Payload::json(&json!({
                            "exists": false,
                            "branch": branch,
                            "commit_sha": Value::Null,
                            "tree_sha": Value::Null,
                            "parents": [],
                        }))
                    }
                }
                _ => Payload::json(&json!({})),
            }
        })
    }
}

async fn load_binding(kernel: &Kernel, session_id: &str, repo: &str) -> Option<CheckoutBinding> {
    let res: KvGetRes = kernel
        .call_service(
            services::STORAGE,
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: NS_PUSH_BINDING.to_owned(),
                key: push_binding_key(session_id, repo),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    res.value.map(|v| serde_json::from_value(v).unwrap())
}

async fn boot_hydrate_test_kernel() -> (Kernel, Arc<StubComputePlugin>, Arc<StubTransfer>) {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, false)
        .await
        .unwrap();
    for id in [
        "nacho.compute.registry",
        "nacho.compute.local",
        "nacho.runtime.cloudflare",
        "nacho.github",
    ] {
        let _ = kernel.unload(id).await;
    }
    let compute = Arc::new(StubComputePlugin::new("gen-1", "ws-1"));
    kernel
        .register_plugin(
            Arc::clone(&compute) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(StubGithubPlugin::new()), Payload::empty())
        .await
        .unwrap();
    let transfer = Arc::new(StubTransfer::default());
    seed_mock_profile(&kernel).await;
    let rooms = Arc::new(
        DynaRoomsNativePlugin::new()
            .with_compute_hydrate(Arc::clone(&transfer) as Arc<dyn ComputeHydrateTransfer>),
    );
    kernel.register_plugin(rooms, Payload::empty()).await.unwrap();
    kernel
        .register_plugin(Arc::new(DynaJobsNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    (kernel, compute, transfer)
}

async fn seed_mock_profile(kernel: &Kernel) {
    kernel
        .register_plugin(
            Arc::new(dyna_accounts::DynaAccountsPlugin::new()),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
        .call_service(
            dyna_accounts_contracts::ACCOUNTS_SERVICE,
            dyna_accounts_contracts::REGISTER_PROVIDER,
            Payload::json(&json!({
                "plugin_id": "test.mock",
                "provider": { "id": "mock", "name": "Mock", "icon": "", "service": "service.mock" }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    kernel
        .call_service(
            dyna_accounts_contracts::ACCOUNTS_SERVICE,
            dyna_accounts_contracts::UPSERT_ACCOUNT,
            Payload::json(&dyna_accounts_contracts::UpsertAccountReq {
                id: "hydrate-test-account".to_owned(),
                provider_id: "mock".to_owned(),
                label: "mock".to_owned(),
                identity: "mock@test".to_owned(),
                state: dyna_accounts_contracts::AccountState::Active,
                reason: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(dyna_profiles::DynaProfilesNativePlugin::new()),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
        .call_service(
            dyna_profiles::SERVICE,
            "create",
            Payload::json(&json!({
                "profile": { "name": "default", "provider": "mock", "model": "mock" }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

async fn create_room_with_repo(kernel: &Kernel, repo: &str) -> String {
    let created: Value = kernel
        .call_service(
            "service.dyna_rooms",
            "create_room",
            Payload::json(&json!({
                "name": "lab",
                "root_name": "root",
                "root_profile": "default",
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let room_id = created["room"]["id"].as_str().unwrap().to_owned();
    let session_id = created["room"]["root_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    kernel
        .call_service(
            "service.dyna_rooms",
            "register_repo",
            Payload::json(&json!({ "room_id": room_id, "repo": repo })).unwrap(),
        )
        .await
        .unwrap();
    session_id
}

async fn invoke_run_command(kernel: &Kernel, session_id: &str, command: &str) {
    let req = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": command }),
        parent_call_id: None,
    };
    let _ = kernel
        .call_service(
            "service.dyna_jobs",
            "invoke_tool",
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn run_command_triggers_hydration_and_mid_turn_restore_rebind() {
    let (kernel, compute, transfer) = boot_hydrate_test_kernel().await;
    transfer.probes.lock().unwrap().push_back(ProbeComputeRepoRes {
        generation: "gen-1".to_owned(),
        workspace_id: "ws-1".to_owned(),
        state: ComputeCheckoutProbeState::Absent,
    });
    transfer
        .hydrates
        .lock()
        .unwrap()
        .push_back(HydrateComputeRepoRes {
            status: ComputeHydrateStatus::Hydrated,
            generation: "gen-1".to_owned(),
            workspace_id: "ws-1".to_owned(),
            repo_subpath: "owner/repo".to_owned(),
            branch: "root".to_owned(),
            head_sha: HEAD_1.to_owned(),
            tree_sha: TREE_1.to_owned(),
        });
    let session_id = create_room_with_repo(&kernel, "owner/repo").await;
    invoke_run_command(&kernel, &session_id, "echo first").await;

    let binding = load_binding(&kernel, &session_id, "owner/repo")
        .await
        .unwrap();
    assert_eq!(binding.workspace_id, "ws-1");
    assert_eq!(
        binding.state,
        CheckoutBindingState::Ready {
            github_parent_sha: COMMIT_1.to_owned(),
            expected_base_tree_sha: TREE_1.to_owned(),
            last_head_sha: Some(HEAD_1.to_owned()),
        }
    );

    compute.set_identity("gen-2", "ws-2");
    transfer.probes.lock().unwrap().push_back(ProbeComputeRepoRes {
        generation: "gen-2".to_owned(),
        workspace_id: "ws-2".to_owned(),
        state: ComputeCheckoutProbeState::PlainCheckout {
            head_sha: Some(HEAD_2.to_owned()),
            has_expected_tree: true,
        },
    });
    invoke_run_command(&kernel, &session_id, "echo second").await;

    let rebound = load_binding(&kernel, &session_id, "owner/repo")
        .await
        .unwrap();
    assert_eq!(rebound.workspace_id, "ws-2");
    assert_eq!(rebound.state, binding.state);
    assert_eq!(transfer.hydrate_reqs.lock().unwrap().len(), 1);
    assert_eq!(transfer.probe_reqs.lock().unwrap().len(), 2);
    let _ = (COMMIT_2, TREE_2);
}

#[test]
fn https_origin_redirect_to_http_loopback_is_rejected() {
    let loopback = Url::parse("http://127.0.0.1:8080/archive.tar.gz").unwrap();
    let err = validate_redirect_url(&loopback, false).unwrap_err();
    assert_eq!(err.code, "insecure_redirect");
    assert!(validate_redirect_url(&loopback, true).is_ok());
}

#[derive(Default)]
struct WorkerCapture {
    body: Mutex<Vec<u8>>,
    auth: Mutex<Option<String>>,
}

async fn mount_cf_hydrate_adapter(worker_url: &str) -> (Kernel, CloudflareComputeHydrate) {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, false)
        .await
        .unwrap();
    let _ = kernel.unload("nacho.runtime.cloudflare").await;
    let cf = Arc::new(RuntimeCloudflareNativePlugin::new());
    kernel
        .register_plugin(Arc::clone(&cf) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    kernel
        .call_service(
            services::STORAGE,
            "kv_put",
            Payload::json(&KvPutReq {
                namespace: "runtime_cf".to_owned(),
                key: "config".to_owned(),
                value: json!({
                    "account": "acct-test",
                    "worker_url": worker_url,
                    "api_token": "cf-worker-token",
                }),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let adapter = CloudflareComputeHydrate::new(cf);
    (kernel, adapter)
}

fn sample_cf_hydrate_req(api_base: &str, token: &str) -> HydrateComputeRepoReq {
    HydrateComputeRepoReq {
        session_id: "ses-loopback".to_owned(),
        provider_id: "cf-container".to_owned(),
        service: "service.compute.cloudflare".to_owned(),
        owner: "resident-labs".to_owned(),
        repo: "dynacho".to_owned(),
        repo_subpath: "resident-labs/dynacho".to_owned(),
        branch: "feature".to_owned(),
        base_commit: COMMIT_1.to_owned(),
        expected_tree_sha: TREE_1.to_owned(),
        expected_generation: "gen-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
        github_api_base: api_base.to_owned(),
        github_auth_scheme: "Bearer".to_owned(),
        github_token: token.to_owned(),
        git_user_name: None,
        git_user_email: None,
    }
}

async fn spawn_mock_cf_worker() -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<WorkerCapture>,
) {
    let capture = Arc::new(WorkerCapture::default());
    let cap = Arc::clone(&capture);
    let worker_app = Router::new().route(
        "/compute/sessions/{sid}/hydrate/repo",
        post(move |headers: HeaderMap, body: Body| {
            let slot = Arc::clone(&cap);
            async move {
                use futures_util::StreamExt as _;
                *slot.auth.lock().unwrap() = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let mut collected = Vec::new();
                let mut stream = body.into_data_stream();
                while let Some(Ok(chunk)) = stream.next().await {
                    collected.extend_from_slice(&chunk);
                }
                *slot.body.lock().unwrap() = collected;
                axum::Json(json!({
                    "status": "hydrated",
                    "generation": "gen-1",
                    "workspace_id": "ws-1",
                    "repo_subpath": "resident-labs/dynacho",
                    "branch": "feature",
                    "head_sha": HEAD_1,
                    "tree_sha": TREE_1,
                }))
            }
        }),
    );
    let (addr, task) = spawn_test_server(worker_app).await;
    (addr, task, capture)
}

#[tokio::test]
async fn cloudflare_hydrate_adapter_streams_cross_origin_redirect_without_github_auth() {
    let fixture = b"\x1f\x8b\x08\x00test-tarball-payload-bytes".to_vec();
    let fixture_resp = fixture.clone();
    let archive_app = Router::new().route(
        "/tarball",
        get(move |headers: HeaderMap| {
            let bytes = fixture_resp.clone();
            async move {
                assert!(headers.get(header::AUTHORIZATION).is_none());
                (StatusCode::OK, bytes)
            }
        }),
    );
    let (archive_addr, archive_task) = spawn_test_server(archive_app).await;

    let target = format!("http://{archive_addr}/tarball");
    let gh_app = Router::new().route(
        "/repos/{owner}/{repo}/tarball/{sha}",
        get(move |headers: HeaderMap| {
            let loc = target.clone();
            async move {
                assert_eq!(
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer ghp_github_only")
                );
                (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
            }
        }),
    );
    let (gh_addr, gh_task) = spawn_test_server(gh_app).await;
    let (worker_addr, worker_task, capture) = spawn_mock_cf_worker().await;

    let (_kernel, adapter) = mount_cf_hydrate_adapter(&format!("http://{worker_addr}")).await;
    let res = adapter
        .hydrate_repo(sample_cf_hydrate_req(
            &format!("http://{gh_addr}"),
            "ghp_github_only",
        ))
        .await
        .unwrap();

    gh_task.abort();
    archive_task.abort();
    worker_task.abort();

    assert_eq!(res.status, ComputeHydrateStatus::Hydrated);
    assert_eq!(*capture.body.lock().unwrap(), fixture);
    assert_eq!(
        *capture.auth.lock().unwrap(),
        Some("Bearer cf-worker-token".to_owned())
    );
}

#[tokio::test]
async fn cloudflare_hydrate_adapter_rejects_chunked_overrun_as_payload_too_large() {
    let gh_app = Router::new().route(
        "/repos/{owner}/{repo}/tarball/{sha}",
        get(|| async {
            let stream = futures_util::stream::iter((0..33).map(|_| {
                Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'x'; 1024 * 1024]))
            }));
            (StatusCode::OK, Body::from_stream(stream)).into_response()
        }),
    );
    let (gh_addr, gh_task) = spawn_test_server(gh_app).await;
    let (worker_addr, worker_task, _capture) = spawn_mock_cf_worker().await;

    let (_kernel, adapter) = mount_cf_hydrate_adapter(&format!("http://{worker_addr}")).await;
    let err = adapter
        .hydrate_repo(sample_cf_hydrate_req(
            &format!("http://{gh_addr}"),
            "ghp_github_only",
        ))
        .await
        .unwrap_err();

    gh_task.abort();
    worker_task.abort();

    assert_eq!(err.code, "payload_too_large");
}
