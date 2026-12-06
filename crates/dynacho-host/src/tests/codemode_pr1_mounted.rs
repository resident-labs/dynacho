use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, DynaJobsNativePlugin, HostError,
    HostFrame, HostFuture, SandboxFrame,
};
use dyna_session_contracts::{
    BoxedRequestStatus, RequestOutcome, TOPIC_BOXED_REQUEST_STATUS, TOPIC_TOOL_DECLARATIONS,
    ToolDeclarations,
};
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_contracts::topics::AGENT_CANCEL_REQUESTED;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::json;
use tokio::sync::{Notify, mpsc};

pub(super) const COMPUTE_SVC: &str = "service.test_pr1_compute";
const MOCK_TOOL_SVC: &str = "service.test_pr1_tool";
const SESSION_ID: &str = "s_pr1_mounted";

pub(super) struct ConfigurableCompute {
    capabilities: Mutex<Vec<ComputeCapability>>,
    ensure_tier: Mutex<ComputeTier>,
    ensure_error: Mutex<Option<(&'static str, &'static str)>>,
    shell_exec_calls: AtomicUsize,
}

impl ConfigurableCompute {
    pub(super) fn new() -> Self {
        Self {
            capabilities: Mutex::new(vec![
                ComputeCapability::WorkspaceFiles,
                ComputeCapability::Shell,
                ComputeCapability::CodeExec,
                ComputeCapability::ExecStream,
            ]),
            ensure_tier: Mutex::new(ComputeTier::Container),
            ensure_error: Mutex::new(None),
            shell_exec_calls: AtomicUsize::new(0),
        }
    }
}

impl PluginInstance for ConfigurableCompute {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.pr1-compute".to_owned(),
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
                    id: "pr1-box".to_owned(),
                    plugin_id: "test.pr1-compute".to_owned(),
                    service: COMPUTE_SVC.to_owned(),
                    label: "PR1 Box".to_owned(),
                    description: "Configurable mock compute".to_owned(),
                    tier: ComputeTier::Container,
                    priority: 100,
                    admission: ProviderAdmission::Open,
                    capabilities: self.capabilities.lock().unwrap().clone(),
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
                    if let Some((code, msg)) = *self.ensure_error.lock().unwrap() {
                        return Err(KernelError::plugin(code, msg));
                    }
                    let req: ComputeEnsureReq = input.parse_json()?;
                    let caps = self.capabilities.lock().unwrap().clone();
                    if req
                        .required_capabilities
                        .iter()
                        .any(|needed| !caps.contains(needed))
                    {
                        return Err(KernelError::plugin(
                            "compute_unavailable",
                            "provider lost required boxed capability",
                        ));
                    }
                    let tier = *self.ensure_tier.lock().unwrap();
                    Payload::json(&ComputeEnsureRes {
                        session_id: req.session_id,
                        provider_id: "pr1-box".to_owned(),
                        service: COMPUTE_SVC.to_owned(),
                        tier,
                        generation: Some("gen-1".to_owned()),
                        workspace_id: Some("ws-1".to_owned()),
                        capabilities: caps,
                        detail: None,
                    })
                }
                "exec" => {
                    self.shell_exec_calls.fetch_add(1, Ordering::SeqCst);
                    Err(KernelError::plugin(
                        "unexpected_shell_exec",
                        "JS must not downgrade to workspace shell exec",
                    ))
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct MockRequestStatusPlugin {
    outcomes: Mutex<VecDeque<RequestOutcome>>,
}

impl PluginInstance for MockRequestStatusPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.pr1-request-status".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(TOPIC_BOXED_REQUEST_STATUS, 0)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_BOXED_REQUEST_STATUS {
                let mut status: BoxedRequestStatus = data.parse_json()?;
                status.outcome = self.outcomes.lock().unwrap().pop_front();
                return Ok(InterceptOutcome::Pass(Payload::json(&status)?));
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }
}

#[derive(Default)]
pub(super) struct CountingTool {
    pub(super) calls: AtomicUsize,
}

impl PluginInstance for CountingTool {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.pr1-counting-tool".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MOCK_TOOL_SVC.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MOCK_TOOL_SVC)?;
            let req = RegisterToolReq {
                plugin_id: "test.pr1-counting-tool".to_owned(),
                service: MOCK_TOOL_SVC.to_owned(),
                def: ToolDef {
                    name: "probe_tool".to_owned(),
                    description: "Counted tool for Stop test.".to_owned(),
                    parameters: json!({ "type": "object", "properties": {} }),
                },
            };
            ctx.call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        _: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(method, "invoke_tool");
            self.calls.fetch_add(1, Ordering::SeqCst);
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: "ok".to_owned(),
                output: "dispatched".to_owned(),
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

struct ChannelStream {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
    sent_notify: Arc<Notify>,
}

impl BoxedStream for ChannelStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        Box::pin(async move { Ok(self.rx.recv().await) })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        self.sent.lock().unwrap().push(frame);
        self.sent_notify.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub(super) struct ScriptedTransport {
    rx: Mutex<Option<mpsc::UnboundedReceiver<SandboxFrame>>>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
    sent_notify: Arc<Notify>,
    open_error: Mutex<Option<HostError>>,
    opens: AtomicUsize,
}

struct LiveTransport {
    transport: Arc<ScriptedTransport>,
    tx: mpsc::UnboundedSender<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
    sent_notify: Arc<Notify>,
}

impl ScriptedTransport {
    pub(super) fn from_frames(
        frames: Vec<SandboxFrame>,
    ) -> (Arc<Self>, Arc<Mutex<Vec<HostFrame>>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        for frame in frames {
            tx.send(frame).unwrap();
        }
        drop(tx);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(Self {
            rx: Mutex::new(Some(rx)),
            sent: Arc::clone(&sent),
            sent_notify: Arc::new(Notify::new()),
            open_error: Mutex::new(None),
            opens: AtomicUsize::new(0),
        });
        (transport, sent)
    }

    fn live() -> LiveTransport {
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_notify = Arc::new(Notify::new());
        let transport = Arc::new(Self {
            rx: Mutex::new(Some(rx)),
            sent: Arc::clone(&sent),
            sent_notify: Arc::clone(&sent_notify),
            open_error: Mutex::new(None),
            opens: AtomicUsize::new(0),
        });
        LiveTransport {
            transport,
            tx,
            sent,
            sent_notify,
        }
    }

    fn failing(code: &str, message: &str) -> Arc<Self> {
        Arc::new(Self {
            rx: Mutex::new(None),
            sent: Arc::new(Mutex::new(Vec::new())),
            sent_notify: Arc::new(Notify::new()),
            open_error: Mutex::new(Some(HostError::new(code, message))),
            opens: AtomicUsize::new(0),
        })
    }
}

impl BoxedStreamTransport for ScriptedTransport {
    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = self.open_error.lock().unwrap().clone() {
            return Box::pin(async move { Err(err) });
        }
        let rx = self.rx.lock().unwrap().take().unwrap();
        let stream: Box<dyn BoxedStream> = Box::new(ChannelStream {
            rx,
            sent: Arc::clone(&self.sent),
            sent_notify: Arc::clone(&self.sent_notify),
        });
        Box::pin(async move { Ok(stream) })
    }
}

async fn boot_pr1_kernel(
    compute: Arc<ConfigurableCompute>,
    transport: Arc<dyn BoxedStreamTransport>,
    extra: Vec<Arc<dyn PluginInstance>>,
) -> Kernel {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    let _ = kernel.unload("nacho.compute.local").await;
    kernel
        .register_plugin(compute as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(dyna_session_adapter::SessionAdapterNativePlugin::new()),
            Payload::empty(),
        )
        .await
        .unwrap();
    for plugin in extra {
        kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    kernel
        .register_plugin(
            Arc::new(DynaJobsNativePlugin::with_boxed_transport(transport)),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
}

async fn invoke_code_exec(kernel: &Kernel, code: &str) -> InvokeToolRes {
    kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: SESSION_ID.to_owned(),
                tool_name: "code_exec".to_owned(),
                arguments: json!({
                    "code": code,
                    "description": "pr1 mounted test",
                    "language": "js",
                }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn capability_loss_after_list_and_pin_disagreement_fail_closed() {
    let compute = Arc::new(ConfigurableCompute::new());
    let (transport, _) = ScriptedTransport::from_frames(vec![SandboxFrame::Exit {
        code: 0,
        output_truncated: false,
    }]);
    let kernel = boot_pr1_kernel(
        Arc::clone(&compute),
        Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>,
        Vec::new(),
    )
    .await;
    let listed: nacho_contracts::tools::ListToolsRes = kernel
        .call_service(
            services::TOOLS,
            "list_defs",
            Payload::json(&nacho_contracts::tools::ListToolsReq {
                session_id: Some(SESSION_ID.to_owned()),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let declared: ToolDeclarations = kernel
        .emit(
            TOPIC_TOOL_DECLARATIONS,
            Payload::json(&ToolDeclarations {
                session_id: SESSION_ID.to_owned(),
                tools: listed.tools,
                boxed_tool: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(declared.boxed_tool.as_deref(), Some("code_exec"));

    *compute.capabilities.lock().unwrap() = vec![ComputeCapability::Shell, ComputeCapability::CodeExec];
    let lost_cap = invoke_code_exec(&kernel, "return 1;").await;
    assert!(!lost_cap.ok && lost_cap.summary == "error [compute_unavailable]", "{lost_cap:?}");
    assert_eq!(transport.opens.load(Ordering::SeqCst), 0);
    assert_eq!(compute.shell_exec_calls.load(Ordering::SeqCst), 0);

    compute.capabilities.lock().unwrap().push(ComputeCapability::ExecStream);
    *compute.ensure_tier.lock().unwrap() = ComputeTier::Isolate;
    let isolate_res = invoke_code_exec(&kernel, "return 1;").await;
    assert!(!isolate_res.ok && isolate_res.summary == "error [boxed_tools_need_box]", "{isolate_res:?}");
    assert_eq!(transport.opens.load(Ordering::SeqCst), 0);
    assert_eq!(compute.shell_exec_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stale_generation_on_open_stream_fails_closed_without_workspace_downgrade() {
    let stale_compute = Arc::new(ConfigurableCompute::new());
    let stale_transport =
        ScriptedTransport::failing("stale_generation", "sandbox generation mismatch");
    let stale_kernel = boot_pr1_kernel(
        Arc::clone(&stale_compute),
        Arc::clone(&stale_transport) as Arc<dyn BoxedStreamTransport>,
        Vec::new(),
    )
    .await;
    let stale_res = invoke_code_exec(&stale_kernel, "return 1;").await;
    assert!(!stale_res.ok, "{stale_res:?}");
    assert!(
        stale_res.output.contains("sandbox generation mismatch"),
        "{stale_res:?}"
    );
    assert_eq!(stale_transport.opens.load(Ordering::SeqCst), 1);
    assert_eq!(stale_compute.shell_exec_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wait_for_request_approval_and_denial_over_mounted_boxed_stream() {
    let compute = Arc::new(ConfigurableCompute::new());
    let status_plugin = Arc::new(MockRequestStatusPlugin {
        outcomes: Mutex::new(VecDeque::from([
            RequestOutcome::Pending,
            RequestOutcome::Allowed {
                result: json!({ "ok": true, "summary": "approved" }),
            },
            RequestOutcome::Denied {
                reason: "denied by root".to_owned(),
            },
        ])),
    });
    let req_frame = |id: &str, op: &str| SandboxFrame::ToolReq {
        id: id.to_owned(),
        method: "requests/status".to_owned(),
        params: json!({ "id": op }),
    };
    let (transport, sent) = ScriptedTransport::from_frames(vec![
        req_frame("1", "op_approve"),
        req_frame("2", "op_approve"),
        req_frame("3", "op_deny"),
        SandboxFrame::Stdout {
            chunk: "requests-checked\n".to_owned(),
        },
        SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        },
    ]);
    let kernel = boot_pr1_kernel(
        compute,
        transport as Arc<dyn BoxedStreamTransport>,
        vec![status_plugin as Arc<dyn PluginInstance>],
    )
    .await;
    let res = invoke_code_exec(&kernel, "await tools.waitForRequest('op_approve');").await;
    assert!(res.ok && res.output == "requests-checked\n", "{res:?}");

    let frames = sent.lock().unwrap();
    let states: Vec<(&str, &str)> = frames
        .iter()
        .map(|frame| match frame {
            HostFrame::ToolRes {
                id,
                result: Some(val),
                error: None,
            } => (id.as_str(), val["state"].as_str().unwrap()),
            other => panic!("expected successful ToolRes, got {other:?}"),
        })
        .collect();
    assert_eq!(states, vec![("1", "pending"), ("2", "allowed"), ("3", "denied")]);
    match &frames[2] {
        HostFrame::ToolRes { result: Some(val), .. } => {
            assert_eq!(val["reason"], "denied by root");
        }
        other => panic!("expected denied ToolRes, got {other:?}"),
    }
}

async fn wait_sent<F: Fn(&[HostFrame]) -> bool>(
    sent: &Mutex<Vec<HostFrame>>,
    notify: &Notify,
    predicate: F,
    label: &str,
) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !predicate(&sent.lock().unwrap()) {
            notify.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

#[tokio::test]
async fn stop_cancels_mounted_boxed_stream_and_forbids_new_dispatch() {
    let compute = Arc::new(ConfigurableCompute::new());
    let tool = Arc::new(CountingTool::default());
    let LiveTransport {
        transport,
        tx,
        sent,
        sent_notify,
    } = ScriptedTransport::live();
    let kernel = Arc::new(
        boot_pr1_kernel(
            compute,
            transport as Arc<dyn BoxedStreamTransport>,
            vec![Arc::clone(&tool) as Arc<dyn PluginInstance>],
        )
        .await,
    );

    let kernel_run = Arc::clone(&kernel);
    let run = tokio::spawn(async move { invoke_code_exec(&kernel_run, "await work();").await });

    tx.send(SandboxFrame::ToolReq {
        id: "before-stop".to_owned(),
        method: "tools/call".to_owned(),
        params: json!({ "name": "probe_tool", "arguments": {} }),
    })
    .unwrap();
    wait_sent(&sent, &sent_notify, |f| !f.is_empty(), "initial ToolRes").await;
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);

    kernel
        .emit(
            AGENT_CANCEL_REQUESTED,
            Payload::json(&json!({ "session_id": SESSION_ID })).unwrap(),
        )
        .await
        .unwrap();
    wait_sent(
        &sent,
        &sent_notify,
        |f| f.iter().any(|frame| matches!(frame, HostFrame::Cancel)),
        "Cancel frame",
    )
    .await;
    tx.send(SandboxFrame::ToolReq {
        id: "after-stop".to_owned(),
        method: "tools/call".to_owned(),
        params: json!({ "name": "probe_tool", "arguments": {} }),
    })
    .unwrap();
    tx.send(SandboxFrame::Cancelled).unwrap();

    let res = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("timed out waiting for cancelled run")
        .unwrap();
    assert!(!res.ok, "{res:?}");
    assert_eq!(
        tool.calls.load(Ordering::SeqCst),
        1,
        "no new tool call may be dispatched after Stop"
    );
}
