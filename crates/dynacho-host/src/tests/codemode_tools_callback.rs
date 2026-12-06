use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, DynaJobsNativePlugin, HostError,
    HostFrame, HostFuture, SandboxFrame,
};
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{
    InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes, PreInvokePayload, RegisterToolReq,
    SetSessionToolModeReq, ToolMode,
};
use nacho_contracts::topics;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};

const COMPUTE_SVC: &str = "service.test_codemode_compute";
const ROOM_TOOL_SVC: &str = "service.test_codemode_room_tool";
const SESSION_ID: &str = "s_codemode_only";

struct MockComputeProvider;

impl PluginInstance for MockComputeProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.codemode-compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![COMPUTE_SVC.to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(COMPUTE_SVC)?;
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: "test-box".to_owned(),
                    plugin_id: "test.codemode-compute".to_owned(),
                    service: COMPUTE_SVC.to_owned(),
                    label: "Test Box".to_owned(),
                    description: "Mock container compute".to_owned(),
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
                        provider_id: "test-box".to_owned(),
                        service: COMPUTE_SVC.to_owned(),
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

#[derive(Default)]
struct MockRoomTool {
    calls: Mutex<Vec<InvokeToolReq>>,
    pre_invokes: Mutex<Vec<String>>,
}

impl PluginInstance for MockRoomTool {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.codemode-room-tool".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![ROOM_TOOL_SVC.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(ROOM_TOOL_SVC)?;
            let _ = ctx.intercept(topics::TOOLS_PRE_INVOKE, 0)?;
            let req = RegisterToolReq {
                plugin_id: "test.codemode-room-tool".to_owned(),
                service: ROOM_TOOL_SVC.to_owned(),
                def: ToolDef {
                    name: "room_ping".to_owned(),
                    description: "Ping a room tool from codemode.".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "msg": { "type": "string" } }
                    }),
                },
            };
            ctx.call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == topics::TOOLS_PRE_INVOKE
                && let Ok(payload) = data.parse_json::<PreInvokePayload>()
            {
                self.pre_invokes.lock().unwrap().push(payload.tool_name);
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(method, "invoke_tool");
            let req: InvokeToolReq = input.parse_json()?;
            self.calls.lock().unwrap().push(req);
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: "pong".to_owned(),
                output: "room_pong".to_owned(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                run_id: None,
                images: Vec::new(),
                exit_code: None,
            })
        })
    }
}

struct MockStream {
    frames: VecDeque<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStream for MockStream {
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

struct MockTransport {
    sent: Arc<Mutex<Vec<HostFrame>>>,
}

impl BoxedStreamTransport for MockTransport {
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
                    "name": "room_ping",
                    "arguments": { "msg": "from-codemode" }
                }),
            },
            SandboxFrame::ToolReq {
                id: "3".to_owned(),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "code_exec",
                    "arguments": { "code": "return 1;" }
                }),
            },
            SandboxFrame::Stdout {
                chunk: "codemode-ok\n".to_owned(),
            },
            SandboxFrame::Exit {
                code: 0,
                output_truncated: false,
            },
        ]);
        let stream: Box<dyn BoxedStream> = Box::new(MockStream {
            frames,
            sent: Arc::clone(&self.sent),
        });
        Box::pin(async move { Ok(stream) })
    }
}

async fn invoke_tool(
    kernel: &nacho_kernel::Kernel,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: SESSION_ID.to_owned(),
                tool_name: tool_name.to_owned(),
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

fn assert_tools_list_frame(frame: &HostFrame) {
    let HostFrame::ToolRes { id, result, error } = frame else {
        panic!("expected ToolRes for tools/list, got {frame:?}");
    };
    assert_eq!(id, "1");
    assert!(error.is_none());
    let names: Vec<&str> = result.as_ref().unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"room_ping"), "missing room_ping: {names:?}");
    assert!(!names.contains(&"code_exec"));
    assert!(!names.contains(&"run_command"));
}

fn assert_codemode_callbacks(sent: &[HostFrame]) {
    assert_eq!(sent.len(), 3);
    assert_tools_list_frame(&sent[0]);
    let HostFrame::ToolRes { id, result, error } = &sent[1] else {
        panic!("expected ToolRes for room_ping, got {:?}", sent[1]);
    };
    assert_eq!(id, "2");
    assert!(error.is_none());
    let res = result.as_ref().unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["output"], "room_pong");
    let HostFrame::ToolRes { id, result, error } = &sent[2] else {
        panic!("expected ToolRes for code_exec, got {:?}", sent[2]);
    };
    assert_eq!(id, "3");
    assert!(result.is_none());
    assert_eq!(error.as_ref().unwrap().code, "tool_excluded");
}

async fn setup_codemode_kernel() -> (
    nacho_kernel::Kernel,
    Arc<MockRoomTool>,
    Arc<Mutex<Vec<HostFrame>>>,
) {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    let _ = kernel.unload("nacho.compute.local").await;
    let room_tool = Arc::new(MockRoomTool::default());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(MockTransport {
        sent: Arc::clone(&sent),
    });
    for plugin in [
        Arc::new(MockComputeProvider) as Arc<dyn PluginInstance>,
        Arc::clone(&room_tool) as Arc<dyn PluginInstance>,
        Arc::new(dyna_session_adapter::SessionAdapterNativePlugin::new())
            as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(transport)) as Arc<dyn PluginInstance>,
    ] {
        kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    kernel
        .call_service(
            services::TOOLS,
            "set_session_tool_mode",
            Payload::json(&SetSessionToolModeReq {
                session_id: SESSION_ID.to_owned(),
                mode: ToolMode::CodemodeOnly,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    (kernel, room_tool, sent)
}

#[tokio::test]
async fn codemode_only_allows_tools_callbacks_while_gating_direct_model_calls() {
    let (kernel, room_tool, sent) = setup_codemode_kernel().await;
    let listed: ListToolsRes = kernel
        .call_service(
            services::TOOLS,
            "list_defs",
            Payload::json(&ListToolsReq {
                session_id: Some(SESSION_ID.to_owned()),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let direct_names: Vec<&str> = listed.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(direct_names, vec!["code_exec"]);

    let direct_blocked = invoke_tool(&kernel, "room_ping", json!({ "msg": "direct" })).await;
    assert!(!direct_blocked.ok);
    assert!(
        direct_blocked
            .output
            .contains("disabled in codemode_only tool mode"),
        "{direct_blocked:?}"
    );
    assert!(room_tool.calls.lock().unwrap().is_empty());

    let code_res = invoke_tool(
        &kernel,
        "code_exec",
        json!({
            "code": "return await tools.room_ping({ msg: 'from-codemode' });",
            "description": "call room_ping via codemode",
            "language": "js"
        }),
    )
    .await;
    assert!(code_res.ok, "{code_res:?}");
    assert_eq!(code_res.output, "codemode-ok\n");
    assert_eq!(code_res.backend_used.as_deref(), Some("sandbox"));
    assert!(code_res.run_id.as_deref().is_some_and(|id| !id.is_empty()));

    assert_codemode_callbacks(&sent.lock().unwrap());
    let calls = room_tool.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].session_id, SESSION_ID);
    assert_eq!(calls[0].tool_name, "room_ping");
    assert_eq!(calls[0].arguments, json!({ "msg": "from-codemode" }));
    let pre_invokes = room_tool.pre_invokes.lock().unwrap();
    assert!(
        pre_invokes.iter().any(|name| name == "room_ping"),
        "expected tools.pre_invoke for room_ping, got {pre_invokes:?}"
    );
}
