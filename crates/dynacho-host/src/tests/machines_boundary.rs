use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use dyna_accounts_contracts::{ACCOUNTS_SERVICE, AccountState, UPSERT_ACCOUNT, UpsertAccountReq};
use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, DynaJobsNativePlugin, HostError,
    HostFrame, HostFuture, SandboxFrame,
};
use dyna_machines::{DynaMachinesNativePlugin, SshBinaries};
use dyna_machines_contracts::{
    EnrollMachineReq, EnrollMachineRes, GetMachineReq, GetMachineRes, ListMachinesRes,
    MACHINES_SERVICE, METHOD_ENROLL, METHOD_GET, METHOD_LIST, SshProfile,
};
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::{
    InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes, SetSessionToolModeReq, ToolMode,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::http::{build_connect_router, build_router};

use super::*;

const TEST_COMPUTE_SVC: &str = "service.test_machines_boundary_compute";
const CODEMODE_SESSION_ID: &str = "s_machines_boundary_codemode";

const FAKE_ACP_CLI: &str = r#"#!/bin/sh
root=${0%/*}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*) result='{"sessionId":"s_mcp_m"}' ;;
        *'"method":"session/set_config_option"'*) result='{}' ;;
        *'"method":"session/prompt"'*)
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s_mcp_m","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}\n'
            result='{"stopReason":"end_turn"}' ;;
        *) continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

fn sample_enroll_body() -> Value {
    json!({
        "slug": "ovh-rise5",
        "label": "OVH Rise 5",
        "exec_ssh": {
            "destination": "192.0.2.10",
            "port": 22,
            "user": "dyna",
            "identity_file": "/etc/dynacho/keys/id_ed25519",
            "host_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER"
        }
    })
}

fn sample_enroll_req() -> EnrollMachineReq {
    EnrollMachineReq {
        slug: "ovh-rise5".to_owned(),
        label: "OVH Rise 5".to_owned(),
        state: None,
        exec_ssh: SshProfile {
            destination: "192.0.2.10".to_owned(),
            port: 22,
            user: "dyna".to_owned(),
            identity_file: "/etc/dynacho/keys/id_ed25519".to_owned(),
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER"
                .to_owned(),
        },
    }
}

#[tokio::test]
async fn session_tools_cannot_see_or_invoke_machines() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let listed: ListToolsRes = host
        .kernel
        .call_service(
            services::TOOLS,
            "list_defs",
            Payload::json(&ListToolsReq {
                session_id: Some("s_machines_check".to_owned()),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    for tool in &listed.tools {
        let lower = tool.name.to_ascii_lowercase();
        assert!(
            !lower.contains("machine") && !lower.contains("ssh"),
            "unexpected raw machine tool exposed: {}",
            tool.name
        );
    }
    for name in [
        "machines",
        "service.machines",
        "service.machines::exec_shell",
        "machine_probe",
        "service.dyna_machine_tools",
        "service.dyna_machine_tools::invoke_tool",
        "service.dyna_machine_tools::set_room_eligibility",
    ] {
        let res: InvokeToolRes = host
            .kernel
            .call_service(
                services::TOOLS,
                "invoke",
                Payload::json(&InvokeToolReq {
                    session_id: "s_machines_check".to_owned(),
                    tool_name: name.to_owned(),
                    arguments: json!({}),
                    parent_call_id: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(!res.ok, "tool {name} must not succeed: {res:?}");
        assert_eq!(
            res.output,
            format!("tool {name} is not registered"),
            "expected exact unregistered-tool boundary refusal for {name}, got: {res:?}"
        );
    }
    host.shutdown().await;
}

struct MockBoundaryCompute;

impl PluginInstance for MockBoundaryCompute {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.machines-boundary-compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![TEST_COMPUTE_SVC.to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(TEST_COMPUTE_SVC)?;
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: "test-boundary-box".to_owned(),
                    plugin_id: "test.machines-boundary-compute".to_owned(),
                    service: TEST_COMPUTE_SVC.to_owned(),
                    label: "Boundary Box".to_owned(),
                    description: "Mock compute for machines boundary test".to_owned(),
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
                        provider_id: "test-boundary-box".to_owned(),
                        service: TEST_COMPUTE_SVC.to_owned(),
                        tier: ComputeTier::Container,
                        generation: Some("gen-1".to_owned()),
                        workspace_id: Some("ws-1".to_owned()),
                        capabilities: vec![
                            ComputeCapability::WorkspaceFiles,
                            ComputeCapability::Shell,
                            ComputeCapability::CodeExec,
                            ComputeCapability::ExecStream,
                        ],
                        detail: None,
                    })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct MockBoundaryStream {
    frames: VecDeque<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStream for MockBoundaryStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        let next = self.frames.pop_front();
        Box::pin(async move { Ok(next) })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        self.sent.lock().unwrap().push(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct MockBoundaryTransport {
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStreamTransport for MockBoundaryTransport {
    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        let frames = VecDeque::from([
            SandboxFrame::ToolReq {
                id: "1".to_owned(),
                method: "tools/list".to_owned(),
                params: json!({}),
            },
            SandboxFrame::ToolReq {
                id: "2".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "service.machines",
                    "arguments": { "method": "list" }
                }),
            },
            SandboxFrame::ToolReq {
                id: "3".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "service.machines::exec_shell",
                    "arguments": {}
                }),
            },
            SandboxFrame::ToolReq {
                id: "4".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "service.dyna_machine_tools::invoke_tool",
                    "arguments": {}
                }),
            },
            SandboxFrame::ToolReq {
                id: "5".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "service.dyna_machine_tools::set_room_eligibility",
                    "arguments": {}
                }),
            },
            SandboxFrame::Exit {
                code: 0,
                output_truncated: false,
            },
        ]);
        let stream: Box<dyn BoxedStream> = Box::new(MockBoundaryStream {
            frames,
            sent: Arc::clone(&self.sent),
        });
        Box::pin(async move { Ok(stream) })
    }
}

#[tokio::test]
async fn boxed_codemode_callbacks_cannot_list_or_invoke_machines() {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    let _ = kernel.unload("nacho.compute.local").await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(MockBoundaryTransport {
        sent: Arc::clone(&sent),
    });
    for plugin in [
        Arc::new(MockBoundaryCompute) as Arc<dyn PluginInstance>,
        Arc::new(DynaMachinesNativePlugin::new()) as Arc<dyn PluginInstance>,
        Arc::new(dyna_session_adapter::SessionAdapterNativePlugin::new())
            as Arc<dyn PluginInstance>,
        Arc::new(dyna_ops::DynaOpsNativePlugin::new()) as Arc<dyn PluginInstance>,
        Arc::new(dyna_machine_tools::DynaMachineToolsNativePlugin::new()) as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(transport)) as Arc<dyn PluginInstance>,
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }
    kernel
        .call_service(
            services::TOOLS,
            "set_session_tool_mode",
            Payload::json(&SetSessionToolModeReq {
                session_id: CODEMODE_SESSION_ID.to_owned(),
                mode: ToolMode::CodemodeOnly,
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let code_res: InvokeToolRes = kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: CODEMODE_SESSION_ID.to_owned(),
                tool_name: "code_exec".to_owned(),
                arguments: json!({
                    "code": "return 0;",
                    "description": "probe machines boundary",
                    "language": "js"
                }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(code_res.ok, "{code_res:?}");
    assert_codemode_frames_block_machines(&sent.lock().unwrap());
}

fn assert_codemode_frames_block_machines(frames: &[HostFrame]) {
    assert_eq!(frames.len(), 5);
    let HostFrame::ToolRes {
        id, result, error, ..
    } = &frames[0]
    else {
        panic!("expected tools/list ToolRes");
    };
    assert_eq!(id, "1");
    assert!(error.is_none());
    let listed_names: Vec<&str> = result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        !listed_names
            .iter()
            .any(|name| name.to_ascii_lowercase().contains("machine")),
        "codemode tools/list exposed machine tool: {listed_names:?}"
    );
    let expected_names = [
        "service.machines",
        "service.machines::exec_shell",
        "service.dyna_machine_tools::invoke_tool",
        "service.dyna_machine_tools::set_room_eligibility",
    ];
    for (frame, name) in frames[1..].iter().zip(expected_names) {
        let HostFrame::ToolRes { result, error, .. } = frame else {
            panic!("expected ToolRes, got {frame:?}");
        };
        assert!(error.is_none(), "unexpected transport error: {frame:?}");
        let res = result.as_ref().expect("missing ToolRes result");
        assert_eq!(res["ok"], false, "codemode call to {name} must fail: {frame:?}");
        assert_eq!(
            res["output"],
            format!("tool {name} is not registered"),
            "expected exact unregistered-tool boundary refusal for {name}, got: {frame:?}"
        );
    }
}

async fn post_mcp_json(client: &wreq::Client, url: &str, auth: &str, body: Value) -> Value {
    let text = client
        .post(url)
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(body.to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn start_acp_boundary_mcp(dir: &std::path::Path) -> (DynachoHost, String, String) {
    let binary = dir.join("fake-acp");
    fs::write(&binary, FAKE_ACP_CLI).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut file = HostFileConfig::default();
    file.plugins.connect.no_tunnel = true;
    file.plugins.agent_cli.agy_binary = Some(binary.clone());
    file.plugins.agent_cli.vibe_binary = Some(binary);
    file.plugins.agent_cli.bind_addr = Some("127.0.0.1:0".to_owned());
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, file, None).unwrap();
    let host = DynachoHost::boot(&config).await.unwrap();
    host.kernel
        .call_service(
            ACCOUNTS_SERVICE,
            UPSERT_ACCOUNT,
            Payload::json(&UpsertAccountReq {
                id: "agy-machines-boundary".to_owned(),
                provider_id: "antigravity".to_owned(),
                label: "agy-machines-boundary".to_owned(),
                identity: "agy@test".to_owned(),
                state: AccountState::Active,
                reason: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let turn_req = json!({
        "session_id": "ses_mcp_machines",
        "turn_id": 1,
        "prompt": "hello",
        "images": [],
        "system_prompt": null,
        "model_config": {
            "provider": "antigravity",
            "model": "gemini-3-pro",
            "account_id": "agy-machines-boundary"
        },
    });
    host.kernel
        .call_service(dyna_acp_providers::SERVICE, "run_external_turn", Payload::json(&turn_req).unwrap())
        .await
        .unwrap();
    let wire: Vec<Value> = fs::read_to_string(dir.join("acp-wire.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let server = &wire
        .iter()
        .find(|f| f["method"] == "session/new")
        .expect("missing session/new frame")["params"]["mcpServers"][0];
    let url = server["url"].as_str().unwrap().to_owned();
    let auth = server["headers"][0]["value"].as_str().unwrap().to_owned();
    (host, url, auth)
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_loopback_mcp_bridge_cannot_list_or_invoke_machines() {
    let dir = tempfile::tempdir().unwrap();
    let (host, url, auth) = start_acp_boundary_mcp(dir.path()).await;

    let client = wreq::Client::new();
    let list_body = post_mcp_json(
        &client,
        &url,
        &auth,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    let tools = list_body["result"]["tools"].as_array().unwrap();
    assert!(
        !tools.iter().any(|t| t["name"].as_str().unwrap_or("").to_ascii_lowercase().contains("machine")),
        "MCP tools/list exposed machine tool: {tools:?}"
    );

    for (id, tool_name) in [
        (2, "service.machines"),
        (3, "service.machines::exec_shell"),
        (4, "service.dyna_machine_tools::invoke_tool"),
        (5, "service.dyna_machine_tools::set_room_eligibility"),
    ] {
        let call_body = post_mcp_json(
            &client,
            &url,
            &auth,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool_name, "arguments": {} }
            }),
        )
        .await;
        assert_eq!(call_body["result"]["isError"], true, "{call_body}");
        assert_eq!(
            call_body["result"]["content"][0]["text"],
            format!("tool {tool_name} is not registered"),
            "expected exact unregistered-tool boundary refusal for MCP call to {tool_name}, got: {call_body}"
        );
    }

    host.shutdown().await;
}

#[tokio::test]
async fn connect_browser_router_rejects_owner_machines_routes_with_404() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let connect_router = build_connect_router(&host);
    for (svc, method) in [
        (MACHINES_SERVICE, "enroll"),
        (MACHINES_SERVICE, "list"),
        (MACHINES_SERVICE, "probe"),
        (MACHINES_SERVICE, "exec_shell"),
        (dyna_machine_tools::SERVICE, "invoke_tool"),
        (dyna_machine_tools::SERVICE, "set_room_eligibility"),
    ] {
        let resp = connect_router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/owner/service/{svc}/{method}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "connect router must return 404 for {svc}/{method}"
        );
    }
    host.shutdown().await;
}

#[tokio::test]
async fn main_host_router_requires_bearer_auth_for_owner_machines_routes() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));

    for (svc, method) in [
        (MACHINES_SERVICE, "enroll"),
        (MACHINES_SERVICE, "list"),
        (MACHINES_SERVICE, "probe"),
        (MACHINES_SERVICE, "exec_shell"),
        (dyna_machine_tools::SERVICE, "invoke_tool"),
        (dyna_machine_tools::SERVICE, "set_room_eligibility"),
    ] {
        let unauth = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/owner/service/{svc}/{method}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            unauth.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated {svc}/{method} must return 401"
        );
    }

    let (enroll_status, enrolled) =
        send_owner_post(&router, "top-secret", MACHINES_SERVICE, "enroll", sample_enroll_body())
            .await;
    assert_eq!(enroll_status, StatusCode::OK, "{enrolled}");
    let enrollment_id = enrolled["record"]["enrollment_id"].as_str().unwrap().to_owned();

    let (list_status, listed) =
        send_owner_post(&router, "top-secret", MACHINES_SERVICE, "list", json!({})).await;
    assert_eq!(list_status, StatusCode::OK, "{listed}");
    assert_eq!(listed["machines"].as_array().unwrap().len(), 1);

    let (state_status, updated) = send_owner_post(
        &router,
        "top-secret",
        MACHINES_SERVICE,
        "set_state",
        json!({ "enrollment_id": enrollment_id, "state": "disabled" }),
    )
    .await;
    assert_eq!(state_status, StatusCode::OK, "{updated}");
    assert_eq!(updated["state"], "disabled");

    let (rm_status, _) = send_owner_post(
        &router,
        "top-secret",
        MACHINES_SERVICE,
        "remove",
        json!({ "enrollment_id": enrollment_id }),
    )
    .await;
    assert_eq!(rm_status, StatusCode::OK);

    host.shutdown().await;
}

#[tokio::test]
async fn main_host_router_rejects_unauthenticated_machines_ui_action() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let router = build_router(&host, Some("top-secret".to_owned()));
    let unauth_ui = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/ui/action")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "surface_id": "dyna.machines.settings",
                        "plugin_id": dyna_machines::ID,
                        "service": MACHINES_SERVICE,
                        "action_id": "machines.probe",
                        "payload": { "enrollment_id": "mch_unauth" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        unauth_ui.status(),
        StatusCode::UNAUTHORIZED,
        "unauthenticated /ui/action targeting service.machines must return 401"
    );
    host.shutdown().await;
}

fn write_sentinel_ssh(dir: &std::path::Path) -> (std::path::PathBuf, SshBinaries) {
    let sentinel = dir.join("ssh-dialed.txt");
    let fake_bin = dir.join("fake-ssh-sentinel");
    fs::write(
        &fake_bin,
        format!("#!/bin/sh\necho dialed > \"{}\"\nexit 0\n", sentinel.display()),
    )
    .unwrap();
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o700)).unwrap();
    let path = fake_bin.to_string_lossy().into_owned();
    (sentinel, SshBinaries { ssh: path })
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_with_persisted_machine_record_never_dials_ssh_at_mount() {
    let dir = tempfile::tempdir().unwrap();
    let args = ServeArgs {
        data_dir: Some(dir.path().to_path_buf()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();

    let first = DynachoHost::boot(&config).await.unwrap();
    let enrolled: EnrollMachineRes = first
        .kernel
        .call_service(MACHINES_SERVICE, METHOD_ENROLL, Payload::json(&sample_enroll_req()).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    first.shutdown().await;

    let rebooted = DynachoHost::boot(&config).await.unwrap();
    let fetched: GetMachineRes = rebooted
        .kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_GET,
            Payload::json(&GetMachineReq { enrollment_id: enrolled.record.enrollment_id.clone() })
                .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let machine = fetched.machine.expect("persisted machine must survive reboot");
    assert_eq!(machine.record.slug, "ovh-rise5");
    assert!(machine.probe.is_none(), "boot must never probe at mount");

    let (sentinel, binaries) = write_sentinel_ssh(dir.path());
    rebooted
        .kernel
        .reload_plugin(
            dyna_machines::ID,
            Arc::new(DynaMachinesNativePlugin::with_ssh_binaries(binaries)),
            None,
        )
        .await
        .unwrap();
    let listed: ListMachinesRes = rebooted
        .kernel
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed.machines.len(), 1);
    assert!(!sentinel.exists(), "remounting with persisted machine must never dial ssh");

    rebooted.shutdown().await;
}

async fn invoke_hostexec(
    host: &DynachoHost,
    session_id: &str,
    arguments: Value,
) -> InvokeToolRes {
    host.kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: "hostexec".to_owned(),
                arguments,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

struct HostexecFixture {
    _dir: tempfile::TempDir,
    dial_log: std::path::PathBuf,
    host: DynachoHost,
    router: axum::Router,
    room_id: String,
    root_id: String,
    child_id: String,
    sibling_id: String,
    machine_id: String,
}

async fn start_child_session(router: &axum::Router, room_id: &str, root_id: &str, name: &str) -> String {
    let (status, resp) = send_owner_post(
        router,
        "top-secret",
        "service.dyna_rooms",
        "owner_start_session",
        json!({ "room_id": room_id, "name": name, "parent": root_id, "profile": "smoke" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    resp["session"]["id"].as_str().unwrap().to_owned()
}

async fn setup_hostexec_fixture_with_ssh(ssh_script: &str) -> HostexecFixture {
    let dir = tempfile::tempdir().unwrap();
    let dial_log = dir.path().join("hostexec-dials.log");
    let fake_ssh = dir.path().join("fake-ssh-hostexec");
    fs::write(
        &fake_ssh,
        ssh_script.replace("__DIAL_LOG__", &dial_log.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o700)).unwrap();

    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    host.kernel
        .reload_plugin(
            dyna_machines::ID,
            Arc::new(DynaMachinesNativePlugin::with_ssh_binaries(SshBinaries {
                ssh: fake_ssh.to_string_lossy().into_owned(),
            })),
            None,
        )
        .await
        .unwrap();

    let router = build_router(&host, Some("top-secret".to_owned()));
    create_smoke_profile(&router).await;
    let (room_status, created_room) = send_owner_post(
        &router,
        "top-secret",
        "service.dyna_rooms",
        "create_room",
        json!({ "name": "hostexec-e2e", "root_profile": "smoke" }),
    )
    .await;
    assert_eq!(room_status, StatusCode::OK, "{created_room}");
    let room_id = created_room["room"]["id"].as_str().unwrap().to_owned();
    let root_id = created_room["root_session"]["id"].as_str().unwrap().to_owned();
    let child_id = start_child_session(&router, &room_id, &root_id, "worker").await;
    let sibling_id = start_child_session(&router, &room_id, &root_id, "sibling").await;

    let enrolled: EnrollMachineRes = host
        .kernel
        .call_service(MACHINES_SERVICE, METHOD_ENROLL, Payload::json(&sample_enroll_req()).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    HostexecFixture {
        _dir: dir,
        dial_log,
        host,
        router,
        room_id,
        root_id,
        child_id,
        sibling_id,
        machine_id: enrolled.record.enrollment_id,
    }
}

async fn setup_hostexec_fixture() -> HostexecFixture {
    setup_hostexec_fixture_with_ssh(
        "#!/bin/sh\necho dialed >> \"__DIAL_LOG__\"\nprintf 'TOP_SECRET_STDOUT_42\\n'\nprintf 'TOP_SECRET_STDERR_99\\n' >&2\nexit 0\n",
    )
    .await
}

async fn assert_op_done_without_leaking(
    fx: &HostexecFixture,
    op_id: &str,
    secrets: &[&str],
) {
    let stored_op: Value = fx
        .host
        .kernel
        .call_service(
            "service.dyna_ops",
            "op_get",
            Payload::json(&json!({ "id": op_id, "room_id": fx.room_id })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(stored_op["operation"]["state"], "done", "{stored_op}");
    let stored_text = stored_op.to_string();
    for secret in secrets {
        assert!(
            !stored_text.contains(secret),
            "output leaked into dyna.ops: {stored_text}"
        );
    }
}

async fn decide_allow_as_root(fx: &HostexecFixture, op_id: &str) -> Value {
    fx.host
        .kernel
        .call_service(
            "service.dyna_ops",
            "op_decide",
            Payload::json(&json!({
                "id": op_id,
                "decision": "allow",
                "reason": "approved for test",
                "actor_session": fx.root_id,
                "grant": false
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn hostexec_e2e_eligibility_ops_approval_one_shot_grant_and_direct_output() {
    let fx = setup_hostexec_fixture().await;

    let refused = invoke_hostexec(
        &fx.host,
        &fx.root_id,
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a" }),
    )
    .await;
    assert!(!refused.ok, "ineligible room must refuse hostexec even for root");
    assert!(!fx.dial_log.exists(), "ineligible run must never dial ssh");

    let (elig_status, elig_body) = send_owner_post(
        &fx.router,
        "top-secret",
        dyna_machine_tools::SERVICE,
        "set_room_eligibility",
        json!({ "room_id": fx.room_id, "enrollment_id": fx.machine_id, "eligible": true }),
    )
    .await;
    assert_eq!(elig_status, StatusCode::OK, "{elig_body}");

    let args = json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a", "cwd": "/srv/app" });
    let pending = invoke_hostexec(&fx.host, &fx.child_id, args.clone()).await;
    assert!(pending.ok, "child run must return requested receipt: {pending:?}");
    let pending_json: Value = serde_json::from_str(&pending.output).unwrap();
    assert_eq!(pending_json["status"], "requested");
    let op_id = pending_json["op_id"].as_str().unwrap().to_owned();
    assert!(!fx.dial_log.exists(), "pending op must not dial ssh before approval");

    let decided = decide_allow_as_root(&fx, &op_id).await;
    assert_eq!(decided["operation"]["state"], "approved", "{decided}");
    assert!(!fx.dial_log.exists(), "one-shot grant must not dial ssh until requester retries");

    let sibling_attempt = invoke_hostexec(&fx.host, &fx.sibling_id, args.clone()).await;
    assert_eq!(serde_json::from_str::<Value>(&sibling_attempt.output).unwrap()["status"], "requested");
    assert!(!fx.dial_log.exists(), "sibling must not consume child grant");

    let consumed = invoke_hostexec(&fx.host, &fx.child_id, args.clone()).await;
    assert!(consumed.ok, "child retry must run and succeed: {consumed:?}");
    assert_eq!(consumed.exit_code, Some(0));
    let out: Value = serde_json::from_str(&consumed.output).unwrap();
    assert_eq!(out["stdout"], "TOP_SECRET_STDOUT_42\n");
    assert_eq!(out["stderr"], "TOP_SECRET_STDERR_99\n");
    assert_eq!(fs::read_to_string(&fx.dial_log).unwrap().lines().count(), 1);
    assert_op_done_without_leaking(&fx, &op_id, &["TOP_SECRET_STDOUT_42", "TOP_SECRET_STDERR_99"])
        .await;

    let repeat = invoke_hostexec(&fx.host, &fx.child_id, args).await;
    let repeat_json: Value = serde_json::from_str(&repeat.output).unwrap();
    assert_eq!(repeat_json["status"], "requested");
    assert_ne!(repeat_json["op_id"], op_id);

    fx.host.shutdown().await;
}

async fn enable_room_machine_and_approve_child_run(fx: &HostexecFixture) -> (String, Value) {
    let (elig_status, _) = send_owner_post(
        &fx.router,
        "top-secret",
        dyna_machine_tools::SERVICE,
        "set_room_eligibility",
        json!({ "room_id": fx.room_id, "enrollment_id": fx.machine_id, "eligible": true }),
    )
    .await;
    assert_eq!(elig_status, StatusCode::OK);

    let pending = invoke_hostexec(
        &fx.host,
        &fx.child_id,
        json!({ "action": "run", "machine": "ovh-rise5", "command": "failing-cmd" }),
    )
    .await;
    assert!(pending.ok, "{pending:?}");
    let op_id = serde_json::from_str::<Value>(&pending.output).unwrap()["op_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let decided: Value = fx
        .host
        .kernel
        .call_service(
            "service.dyna_ops",
            "op_decide",
            Payload::json(&json!({
                "id": op_id,
                "decision": "allow",
                "reason": "approved for failure test",
                "actor_session": fx.root_id,
                "grant": false
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    (op_id, decided)
}

fn assert_failed_exec_res(res: &InvokeToolRes, expected_status: &str, expected_exit: &Value) {
    assert!(!res.ok, "failed exec must return ok=false: {res:?}");
    let out: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(out["ok"], false);
    assert_eq!(out["status"], expected_status);
    assert_eq!(out.get("exit_code").cloned().unwrap_or(Value::Null), *expected_exit);
    assert_eq!(out["stdout"], "SECRET_FAIL_OUT\n");
    assert_eq!(out["stderr"], "SECRET_FAIL_ERR\n");
}

async fn assert_failed_approval_path(
    ssh_script: &str,
    expected_status: &str,
    expected_exit: Value,
) {
    let fx = setup_hostexec_fixture_with_ssh(ssh_script).await;
    let (op_id, decided) = enable_room_machine_and_approve_child_run(&fx).await;
    assert_eq!(decided["operation"]["state"], "approved", "{decided}");

    let args = json!({ "action": "run", "machine": "ovh-rise5", "command": "failing-cmd" });
    let retried = invoke_hostexec(&fx.host, &fx.child_id, args.clone()).await;
    assert_failed_exec_res(&retried, expected_status, &expected_exit);
    assert_op_done_without_leaking(&fx, &op_id, &["SECRET_FAIL_OUT", "SECRET_FAIL_ERR"]).await;

    let log: Value = fx
        .host
        .kernel
        .call_service(
            "service.dyna_rooms",
            "read_feed",
            Payload::json(&json!({ "room_id": fx.room_id, "limit": 50 })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let log_text = log.to_string();
    assert!(!log_text.contains("SECRET_FAIL_OUT") && !log_text.contains("SECRET_FAIL_ERR"));

    let root_direct = invoke_hostexec(&fx.host, &fx.root_id, args).await;
    assert_failed_exec_res(&root_direct, expected_status, &expected_exit);

    fx.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hostexec_e2e_returns_nonzero_exit_and_interrupted_directly_without_leaking_output() {
    assert_failed_approval_path(
        "#!/bin/sh\nprintf 'SECRET_FAIL_OUT\\n'\nprintf 'SECRET_FAIL_ERR\\n' >&2\nexit 42\n",
        "failed",
        json!(42),
    )
    .await;
    assert_failed_approval_path(
        "#!/bin/sh\nprintf 'SECRET_FAIL_OUT\\n'\nprintf 'SECRET_FAIL_ERR\\n' >&2\nexit 255\n",
        "unknown_interrupted",
        Value::Null,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hostexec_rejects_padded_noncanonical_session_id_without_executing() {
    let fx = setup_hostexec_fixture().await;
    let (elig_status, elig_body) = send_owner_post(
        &fx.router,
        "top-secret",
        dyna_machine_tools::SERVICE,
        "set_room_eligibility",
        json!({ "room_id": fx.room_id, "enrollment_id": fx.machine_id, "eligible": true }),
    )
    .await;
    assert_eq!(elig_status, StatusCode::OK, "{elig_body}");

    let args = json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a" });
    for bad_session in [
        format!(" {} ", fx.root_id),
        format!("{} ", fx.child_id),
        String::new(),
        "   ".to_owned(),
    ] {
        let res = invoke_hostexec(&fx.host, &bad_session, args.clone()).await;
        assert!(!res.ok, "noncanonical session_id {bad_session:?} must fail: {res:?}");
    }
    assert!(!fx.dial_log.exists(), "noncanonical session_id must never execute ssh");

    fx.host.shutdown().await;
}
