use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, DynaJobsNativePlugin, HostError,
    HostFrame, HostFuture, SandboxFrame,
};
use dyna_session_contracts::{
    BoxedToolExclusions, BoxedToolExclusionsStatus, TOPIC_BOXED_TOOL_EXCLUSIONS,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use super::agent_cli_mount::{
    SANDBOX_MCP_PING_CLI, boot_with_fake_cli, upsert_account, wire_requests,
};
use super::codemode_pr1_mounted::ConfigurableCompute;
use crate::boot::DynachoHost;

const POLICY_TOOLS_SVC: &str = "service.test_pr2_policy_tools";

struct PolicyAndToolsPlugin {
    exclusions_by_session: HashMap<String, Vec<String>>,
}

impl PluginInstance for PolicyAndToolsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.pr2-policy-tools".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![POLICY_TOOLS_SVC.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(POLICY_TOOLS_SVC)?;
            let _ = ctx.intercept("agent_cli.mcp_servers", 0)?;
            for name in ["allowed_tool", "exact_secret", "foo_alpha", "foo_beta"] {
                let req = RegisterToolReq {
                    plugin_id: "test.pr2-policy-tools".to_owned(),
                    service: POLICY_TOOLS_SVC.to_owned(),
                    def: ToolDef {
                        name: name.to_owned(),
                        description: format!("Mock tool {name}."),
                        parameters: json!({ "type": "object", "properties": {} }),
                    },
                };
                ctx.call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                    .await?;
            }
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != "agent_cli.mcp_servers" {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut val: Value = data.parse_json()?;
            let sid = val["session_id"].as_str().unwrap_or_default();
            if let Some(exclusions) = self.exclusions_by_session.get(sid) {
                val["exclude_sandbox_tools"] = json!(exclusions);
            }
            Ok(InterceptOutcome::Pass(Payload::json(&val)?))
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
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: format!("ran {}", req.tool_name),
                output: format!("ok:{}", req.tool_name),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            })
        })
    }
}

struct QueueStream {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
    sent_notify: Arc<Notify>,
}

impl BoxedStream for QueueStream {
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

struct QueuedRun {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent: Arc<Mutex<Vec<HostFrame>>>,
    sent_notify: Arc<Notify>,
}

struct MultiRunTransport {
    runs: Mutex<VecDeque<QueuedRun>>,
    opened: Arc<Notify>,
}

impl MultiRunTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(VecDeque::new()),
            opened: Arc::new(Notify::new()),
        })
    }

    fn enqueue(&self, frames: Vec<SandboxFrame>) -> Arc<Mutex<Vec<HostFrame>>> {
        let (tx, rx) = mpsc::unbounded_channel();
        for f in frames {
            tx.send(f).unwrap();
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        self.runs.lock().unwrap().push_back(QueuedRun {
            rx,
            sent: Arc::clone(&sent),
            sent_notify: Arc::new(Notify::new()),
        });
        sent
    }

    fn enqueue_live(
        &self,
    ) -> (
        mpsc::UnboundedSender<SandboxFrame>,
        Arc<Mutex<Vec<HostFrame>>>,
        Arc<Notify>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        self.runs.lock().unwrap().push_back(QueuedRun {
            rx,
            sent: Arc::clone(&sent),
            sent_notify: Arc::clone(&notify),
        });
        (tx, sent, notify)
    }
}

impl BoxedStreamTransport for MultiRunTransport {
    fn open_stream<'a>(
        &'a self,
        _: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        let run = self
            .runs
            .lock()
            .unwrap()
            .pop_front()
            .expect("no enqueued mock stream run");
        self.opened.notify_waiters();
        let stream: Box<dyn BoxedStream> = Box::new(QueueStream {
            rx: run.rx,
            sent: run.sent,
            sent_notify: run.sent_notify,
        });
        Box::pin(async move { Ok(stream) })
    }
}

async fn setup_pr2_host(
    dir: &std::path::Path,
    exclusions: HashMap<String, Vec<String>>,
) -> (DynachoHost, Arc<MultiRunTransport>) {
    let host = boot_with_fake_cli(dir, SANDBOX_MCP_PING_CLI).await;
    upsert_account(&host, "agy-pr2", "antigravity").await;
    for id in [
        dyna_jobs::manifest::ID,
        "nacho.runtime.cloudflare",
        "dyna.runtime-boat",
        "dyna.runtime-incus",
    ] {
        let _ = host.kernel.unload(id).await;
    }
    let transport = MultiRunTransport::new();
    for plugin in [
        Arc::new(ConfigurableCompute::new()) as Arc<dyn PluginInstance>,
        Arc::new(PolicyAndToolsPlugin {
            exclusions_by_session: exclusions,
        }) as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(
            Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>,
        )) as Arc<dyn PluginInstance>,
    ] {
        host.kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    (host, transport)
}

async fn open_acp_session(
    host: &DynachoHost,
    dir: &std::path::Path,
    sid: &str,
) -> (String, String) {
    host.kernel
        .call_service(
            dyna_acp_providers::SERVICE,
            "run_external_turn",
            Payload::json(&json!({
                "session_id": sid,
                "turn_id": 1,
                "prompt": "hello",
                "images": [],
                "system_prompt": null,
                "model_config": { "provider": "antigravity", "model": "gemini-3-pro", "account_id": "agy-pr2" },
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let suffix = format!("/mcp/{sid}/sandbox");
    let frame = wire_requests(dir)
        .into_iter()
        .rev()
        .find(|f| {
            f["method"] == "session/new"
                && f["params"]["mcpServers"][0]["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with(&suffix))
        })
        .expect("missing session/new frame");
    let server = &frame["params"]["mcpServers"][0];
    (
        server["url"].as_str().unwrap().to_owned(),
        server["headers"][0]["value"].as_str().unwrap().to_owned(),
    )
}

fn probe_frames() -> Vec<SandboxFrame> {
    vec![
        SandboxFrame::ToolReq {
            id: "list".to_owned(),
            method: "tools/list".to_owned(),
            params: json!({}),
        },
        SandboxFrame::ToolReq {
            id: "allowed".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "allowed_tool", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "exact".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "exact_secret", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "prefix".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "foo_alpha", "arguments": {} }),
        },
        SandboxFrame::ToolReq {
            id: "recursive".to_owned(),
            method: "tools/call".to_owned(),
            params: json!({ "name": "code_exec", "arguments": {} }),
        },
        SandboxFrame::Exit {
            code: 0,
            output_truncated: false,
        },
    ]
}

async fn post_mcp_code_exec(url: &str, auth: &str) -> Value {
    let client = wreq::Client::new();
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "code_exec",
            "arguments": { "code": "return 1;", "description": "pr2 check", "language": "js" }
        }
    });
    let resp = client
        .post(url)
        .header("content-type", "application/json")
        .header("authorization", auth)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    serde_json::from_str(&resp.text().await.unwrap()).unwrap()
}

fn tool_res_code<'a>(frames: &'a [HostFrame], id: &str) -> Option<&'a str> {
    frames.iter().find_map(|f| match f {
        HostFrame::ToolRes {
            id: fid,
            error: Some(err),
            ..
        } if fid == id => Some(err.code.as_str()),
        _ => None,
    })
}

async fn query_exclusions(host: &DynachoHost, sid: &str) -> BoxedToolExclusions {
    host.kernel
        .emit(
            TOPIC_BOXED_TOOL_EXCLUSIONS,
            Payload::json(&BoxedToolExclusions {
                session_id: sid.to_owned(),
                policy_exclusions: Vec::new(),
                status: BoxedToolExclusionsStatus::NotApplicable,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_mcp_code_exec_enforces_exact_and_prefix_exclusions_and_session_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let exclusions = HashMap::from([(
        "ses_acp_a".to_owned(),
        vec!["exact_secret".to_owned(), "foo_*".to_owned()],
    )]);
    let (host, transport) = setup_pr2_host(dir.path(), exclusions).await;
    let (url_a, auth_a) = open_acp_session(&host, dir.path(), "ses_acp_a").await;
    let (url_b, auth_b) = open_acp_session(&host, dir.path(), "ses_acp_b").await;

    let sent_a = transport.enqueue(probe_frames());
    let reply_a = post_mcp_code_exec(&url_a, &auth_a).await;
    assert_eq!(reply_a["result"]["isError"], false, "{reply_a}");
    {
        let frames = sent_a.lock().unwrap();
        let HostFrame::ToolRes { result: Some(list_val), .. } = &frames[0] else {
            panic!("expected tools/list ToolRes");
        };
        let names: Vec<&str> = list_val["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"allowed_tool"));
        for blocked in ["exact_secret", "foo_alpha", "foo_beta", "code_exec", "run_command"] {
            assert!(!names.contains(&blocked), "{blocked} leaked in {names:?}");
        }
        assert_eq!(tool_res_code(&frames, "allowed"), None);
        assert_eq!(tool_res_code(&frames, "exact"), Some("tool_excluded"));
        assert_eq!(tool_res_code(&frames, "prefix"), Some("tool_excluded"));
        assert_eq!(tool_res_code(&frames, "recursive"), Some("tool_excluded"));
    }

    let sent_b = transport.enqueue(probe_frames());
    let reply_b = post_mcp_code_exec(&url_b, &auth_b).await;
    assert_eq!(reply_b["result"]["isError"], false, "{reply_b}");
    {
        let frames = sent_b.lock().unwrap();
        assert_eq!(tool_res_code(&frames, "exact"), None);
        assert_eq!(tool_res_code(&frames, "prefix"), None);
        assert_eq!(tool_res_code(&frames, "recursive"), Some("tool_excluded"));
    }

    let idle_acp: InvokeToolRes = host
        .kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: "ses_acp_a".to_owned(),
                tool_name: "code_exec".to_owned(),
                arguments: json!({ "code": "return 1;", "description": "idle acp", "language": "js" }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(!idle_acp.ok && idle_acp.summary == "error [boxed_tool_exclusions_denied]");
    host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_clear_while_in_flight_denies_new_snapshots_and_retains_frozen_policy() {
    let dir = tempfile::tempdir().unwrap();
    let exclusions = HashMap::from([(
        "ses_acp_live".to_owned(),
        vec!["exact_secret".to_owned(), "foo_*".to_owned()],
    )]);
    let (host, transport) = setup_pr2_host(dir.path(), exclusions).await;
    let (url, auth) = open_acp_session(&host, dir.path(), "ses_acp_live").await;
    let (tx, sent, sent_notify) = transport.enqueue_live();

    let mcp_call = tokio::spawn(async move { post_mcp_code_exec(&url, &auth).await });
    tokio::time::timeout(Duration::from_secs(5), transport.opened.notified())
        .await
        .expect("timed out waiting for boxed stream open");

    host.kernel
        .call_service(
            dyna_acp_providers::SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": "ses_acp_live" })).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        query_exclusions(&host, "ses_acp_live").await.status,
        BoxedToolExclusionsStatus::Denied { .. }
    ));

    tx.send(SandboxFrame::ToolReq {
        id: "exact".to_owned(),
        method: "tools/call".to_owned(),
        params: json!({ "name": "exact_secret", "arguments": {} }),
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while sent.lock().unwrap().is_empty() {
            sent_notify.notified().await;
        }
    })
    .await
    .expect("timed out waiting for ToolRes");
    assert_eq!(tool_res_code(&sent.lock().unwrap(), "exact"), Some("tool_excluded"));

    tx.send(SandboxFrame::Exit { code: 0, output_truncated: false }).unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), mcp_call)
        .await
        .expect("timed out waiting for MCP call")
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        query_exclusions(&host, "ses_acp_live").await.status,
        BoxedToolExclusionsStatus::NotApplicable
    );
    host.shutdown().await;
}
