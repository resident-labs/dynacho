use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNT_SET_PREFERRED, ACCOUNTS_SERVICE};
use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, DynaJobsNativePlugin, HostError,
    HostFrame, HostFuture, SandboxFrame,
};
use dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
use dyna_session_contracts::TOPIC_BOXED_TOOL_EXCLUSIONS;
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_contracts::{services, topics};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::agent_cli_mount::{boot_with_fake_cli, upsert_account, wire_requests};
use super::codemode_pr1_mounted::ConfigurableCompute;
use crate::boot::DynachoHost;

const POLICY_TOOLS_SVC: &str = "service.test_pr2_policy_tools";
const ROOMS: &str = "service.dyna_rooms";

const PR2_FAKE_CLI: &str = r#"#!/bin/sh
root="$(dirname "$0")"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/acp-wire.jsonl"
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            result='{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}' ;;
        *'"method":"session/new"'*)
            n=0
            if [ -f "$root/seq" ]; then n=$(cat "$root/seq"); fi
            n=$((n + 1))
            printf '%s\n' "$n" > "$root/seq"
            result="{\"sessionId\":\"pr2-ses-$n\"}" ;;
        *'"method":"session/resume"'*)
            result='{}' ;;
        *'"method":"session/set_config_option"'*)
            result='{}' ;;
        *'"method":"session/prompt"'*)
            if [ -f "$root/quota-once" ]; then
                rm -f "$root/quota-once"
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":429,"message":"Fixture quota reached. Resets in 8h."}}\n' "$id"
                continue
            fi
            result='{"stopReason":"end_turn"}' ;;
        *)
            result='{}' ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

type ExclusionsMap = Arc<Mutex<HashMap<String, Vec<String>>>>;
type PolicyReplyOverride = Arc<Mutex<Option<Result<Value, KernelError>>>>;

struct PauseGate {
    paused_tx: Mutex<Option<oneshot::Sender<()>>>,
    resume_rx: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

impl PauseGate {
    fn new() -> (Arc<Self>, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (paused_tx, paused_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let gate = Arc::new(Self {
            paused_tx: Mutex::new(Some(paused_tx)),
            resume_rx: tokio::sync::Mutex::new(Some(resume_rx)),
        });
        (gate, paused_rx, resume_tx)
    }
}

pub(super) struct PolicyAndToolsPlugin {
    pub(super) exclusions_by_session: ExclusionsMap,
    policy_override: PolicyReplyOverride,
    pause_gate: Mutex<Option<Arc<PauseGate>>>,
    pre_invoke_gate: Mutex<Option<Arc<PauseGate>>>,
    tool_pause_gate: Mutex<Option<Arc<PauseGate>>>,
    settles_tx: mpsc::UnboundedSender<Value>,
}

impl PolicyAndToolsPlugin {
    pub(super) fn new(settles_tx: mpsc::UnboundedSender<Value>) -> Arc<Self> {
        Arc::new(Self {
            exclusions_by_session: Arc::new(Mutex::new(HashMap::new())),
            policy_override: Arc::new(Mutex::new(None)),
            pause_gate: Mutex::new(None),
            pre_invoke_gate: Mutex::new(None),
            tool_pause_gate: Mutex::new(None),
            settles_tx,
        })
    }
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
            let _ = ctx.intercept(TOPIC_BOXED_TOOL_EXCLUSIONS, -10)?;
            let _ = ctx.intercept(topics::TOOLS_PRE_INVOKE, 0)?;
            let _ = ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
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

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_SESSION_TURN_SETTLED
                && let Ok(val) = data.parse_json::<Value>()
            {
                let _ = self.settles_tx.send(val);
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
            if topic == topics::TOOLS_PRE_INVOKE {
                let val: Value = data.parse_json()?;
                if val["tool_name"].as_str() == Some("code_exec") {
                    let gate = self.pre_invoke_gate.lock().unwrap().take();
                    if let Some(gate) = gate {
                        let paused_tx = gate.paused_tx.lock().unwrap().take();
                        if let Some(tx) = paused_tx {
                            let _ = tx.send(());
                        }
                        let resume_rx = gate.resume_rx.lock().await.take();
                        if let Some(rx) = resume_rx {
                            let _ = rx.await;
                        }
                    }
                }
                return Ok(InterceptOutcome::Pass(data));
            }
            if topic == TOPIC_BOXED_TOOL_EXCLUSIONS {
                let gate = self.pause_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    let paused_tx = gate.paused_tx.lock().unwrap().take();
                    if let Some(tx) = paused_tx {
                        let _ = tx.send(());
                    }
                    let resume_rx = gate.resume_rx.lock().await.take();
                    if let Some(rx) = resume_rx {
                        let _ = rx.await;
                    }
                }
                let reply = self.policy_override.lock().unwrap().take();
                if let Some(reply) = reply {
                    return match reply {
                        Ok(val) => Ok(InterceptOutcome::Halt(Payload::json(&val)?)),
                        Err(err) => Err(err),
                    };
                }
                return Ok(InterceptOutcome::Pass(data));
            }
            if topic != "agent_cli.mcp_servers" {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut val: Value = data.parse_json()?;
            let sid = val["session_id"].as_str().unwrap_or_default();
            if let Some(exclusions) = self.exclusions_by_session.lock().unwrap().get(sid) {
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
            if req.tool_name == "allowed_tool" {
                let gate = self.tool_pause_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    let paused_tx = gate.paused_tx.lock().unwrap().take();
                    if let Some(tx) = paused_tx {
                        let _ = tx.send(());
                    }
                    let resume_rx = gate.resume_rx.lock().await.take();
                    if let Some(rx) = resume_rx {
                        let _ = rx.await;
                    }
                }
            }
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: format!("ran {}", req.tool_name),
                output: format!("ok:{}", req.tool_name),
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

struct QueueStream {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent_tx: mpsc::UnboundedSender<HostFrame>,
}

impl BoxedStream for QueueStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        Box::pin(async move { Ok(self.rx.recv().await) })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        let _ = self.sent_tx.send(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct QueuedRun {
    rx: mpsc::UnboundedReceiver<SandboxFrame>,
    sent_tx: mpsc::UnboundedSender<HostFrame>,
    opened_tx: Option<oneshot::Sender<()>>,
}

pub(super) struct MultiRunTransport {
    runs: Mutex<VecDeque<QueuedRun>>,
}

impl MultiRunTransport {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(VecDeque::new()),
        })
    }

    pub(super) fn enqueue(&self, frames: Vec<SandboxFrame>) -> mpsc::UnboundedReceiver<HostFrame> {
        let (tx, rx) = mpsc::unbounded_channel();
        for f in frames {
            tx.send(f).unwrap();
        }
        let (sent_tx, sent_rx) = mpsc::unbounded_channel();
        self.runs.lock().unwrap().push_back(QueuedRun {
            rx,
            sent_tx,
            opened_tx: None,
        });
        sent_rx
    }

    fn enqueue_live(
        &self,
    ) -> (
        mpsc::UnboundedSender<SandboxFrame>,
        mpsc::UnboundedReceiver<HostFrame>,
        oneshot::Receiver<()>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (sent_tx, sent_rx) = mpsc::unbounded_channel();
        let (opened_tx, opened_rx) = oneshot::channel();
        self.runs.lock().unwrap().push_back(QueuedRun {
            rx,
            sent_tx,
            opened_tx: Some(opened_tx),
        });
        (tx, sent_rx, opened_rx)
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
        if let Some(tx) = run.opened_tx {
            let _ = tx.send(());
        }
        let stream: Box<dyn BoxedStream> = Box::new(QueueStream {
            rx: run.rx,
            sent_tx: run.sent_tx,
        });
        Box::pin(async move { Ok(stream) })
    }
}

struct Pr2Fixture {
    host: DynachoHost,
    transport: Arc<MultiRunTransport>,
    policy: Arc<PolicyAndToolsPlugin>,
    settles_rx: mpsc::UnboundedReceiver<Value>,
}

async fn seed_acp_profiles(host: &DynachoHost) {
    for (name, narrow) in [("acp-ordinary", false), ("acp-narrow", true)] {
        call_svc(
            host,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {
                    "name": name,
                    "provider": "antigravity",
                    "model": "gemini-3-pro",
                    "codemode_only": narrow,
                }
            }),
        )
        .await;
    }
}

async fn setup_pr2_host(dir: &Path) -> Pr2Fixture {
    let host = boot_with_fake_cli(dir, PR2_FAKE_CLI).await;
    upsert_account(&host, "agy-a", "antigravity").await;
    call_svc(
        &host,
        ACCOUNTS_SERVICE,
        ACCOUNT_SET_PREFERRED,
        json!({ "account_id": "agy-a", "preferred": true }),
    )
    .await;
    seed_acp_profiles(&host).await;
    for id in [
        dyna_jobs::manifest::ID,
        "nacho.runtime.cloudflare",
        "dyna.runtime-boat",
        "dyna.runtime-incus",
    ] {
        let _ = host.kernel.unload(id).await;
    }
    let transport = MultiRunTransport::new();
    let (settles_tx, settles_rx) = mpsc::unbounded_channel();
    let policy = Arc::new(PolicyAndToolsPlugin {
        exclusions_by_session: Arc::new(Mutex::new(HashMap::new())),
        policy_override: Arc::new(Mutex::new(None)),
        pause_gate: Mutex::new(None),
        pre_invoke_gate: Mutex::new(None),
        tool_pause_gate: Mutex::new(None),
        settles_tx,
    });
    for plugin in [
        Arc::new(ConfigurableCompute::new()) as Arc<dyn PluginInstance>,
        Arc::clone(&policy) as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(
            Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>,
        )) as Arc<dyn PluginInstance>,
    ] {
        host.kernel
            .register_plugin(plugin, Payload::empty())
            .await
            .unwrap();
    }
    Pr2Fixture {
        host,
        transport,
        policy,
        settles_rx,
    }
}

fn set_policy(fixture: &Pr2Fixture, sid: &str, exclusions: &[&str]) {
    fixture.policy.exclusions_by_session.lock().unwrap().insert(
        sid.to_owned(),
        exclusions.iter().map(|s| (*s).to_owned()).collect(),
    );
}

async fn wait_final_settle(fixture: &mut Pr2Fixture, sid: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = fixture
                .settles_rx
                .recv()
                .await
                .expect("settle channel closed");
            if ev["session_id"].as_str() == Some(sid) && ev["continuation_committed"] != json!(true)
            {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for room turn settlement")
}

fn tool_call_frame(id: &str, name: &str) -> SandboxFrame {
    SandboxFrame::ToolReq {
        id: id.to_owned(),
        method: "tools/call".to_owned(),
        params: json!({ "name": name, "arguments": {} }),
    }
}

pub(super) async fn call_svc(host: &DynachoHost, svc: &str, method: &str, body: Value) -> Value {
    let payload = host
        .kernel
        .call_service(svc, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|err| panic!("{svc}/{method}: {err}"));
    if payload.body.is_empty() {
        Value::Null
    } else {
        payload.parse_json().unwrap()
    }
}

pub(super) async fn create_acp_room(host: &DynachoHost, name: &str, profile: &str) -> (String, String) {
    let room = call_svc(
        host,
        ROOMS,
        "create_room",
        json!({ "name": name, "root_profile": profile, "root_host": "local" }),
    )
    .await;
    (
        room["room"]["id"].as_str().unwrap().to_owned(),
        room["root_session"]["id"].as_str().unwrap().to_owned(),
    )
}

async fn run_managed_turn(
    fixture: &mut Pr2Fixture,
    dir: &Path,
    room_id: &str,
    sid: &str,
    text: &str,
) -> (Value, String, String) {
    call_svc(
        &fixture.host,
        ROOMS,
        "owner_post",
        json!({ "room_id": room_id, "text": text }),
    )
    .await;
    let settled = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = fixture
                .settles_rx
                .recv()
                .await
                .expect("settle channel closed");
            if ev["session_id"].as_str() == Some(sid) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for room turn settlement");
    let (url, auth) = latest_mcp_creds(dir, sid);
    (settled, url, auth)
}

fn latest_mcp_creds(dir: &Path, sid: &str) -> (String, String) {
    let suffix = format!("/mcp/{sid}/sandbox");
    let frame = wire_requests(dir)
        .into_iter()
        .rev()
        .find(|f| {
            matches!(
                f["method"].as_str(),
                Some("session/new" | "session/resume" | "session/load")
            ) && f["params"]["mcpServers"][0]["url"]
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

pub(super) fn probe_frames() -> Vec<SandboxFrame> {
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

pub(super) async fn post_mcp(url: &str, auth: &str, body: Value) -> Value {
    let client = wreq::Client::new();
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

pub(super) async fn post_mcp_code_exec(url: &str, auth: &str) -> Value {
    post_mcp(
        url,
        auth,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "code_exec",
                "arguments": { "code": "return 1;", "description": "pr2 check", "language": "js" }
            }
        }),
    )
    .await
}

pub(super) async fn collect_frames(rx: &mut mpsc::UnboundedReceiver<HostFrame>) -> Vec<HostFrame> {
    let mut out = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        out.push(frame);
    }
    out
}

async fn recv_frame(rx: &mut mpsc::UnboundedReceiver<HostFrame>) -> HostFrame {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for HostFrame")
        .expect("HostFrame channel closed")
}

pub(super) fn assert_tool_res_ok(frames: &[HostFrame], id: &str, expected_output: &str) {
    let found = frames.iter().find_map(|f| match f {
        HostFrame::ToolRes {
            id: fid,
            result: Some(res),
            error: None,
        } if fid == id => Some(res),
        _ => None,
    });
    let res = found.unwrap_or_else(|| panic!("expected ok ToolRes for {id}, got {frames:?}"));
    assert_eq!(res["ok"], true, "ToolRes {id} not ok: {res}");
    assert_eq!(res["output"], expected_output, "ToolRes {id}: {res}");
}

pub(super) fn assert_tool_res_err(frames: &[HostFrame], id: &str, expected_code: &str) {
    let found = frames.iter().find_map(|f| match f {
        HostFrame::ToolRes {
            id: fid,
            error: Some(err),
            ..
        } if fid == id => Some(err.code.as_str()),
        _ => None,
    });
    assert_eq!(found, Some(expected_code), "frames: {frames:?}");
}

async fn invoke_code_exec_direct(host: &DynachoHost, sid: &str) -> InvokeToolRes {
    host.kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: sid.to_owned(),
                tool_name: "code_exec".to_owned(),
                arguments: json!({ "code": "return 1;", "description": "direct", "language": "js" }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn job_count(host: &DynachoHost, _sid: &str) -> usize {
    let res = call_svc(
        host,
        services::STORAGE,
        "kv_list",
        json!({ "namespace": dyna_jobs::manifest::NAMESPACE, "prefix": "job:" }),
    )
    .await;
    res["entries"].as_array().map_or(0, Vec::len)
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_mcp_code_exec_enforces_exact_and_prefix_exclusions_and_session_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    let (room_a, sid_a) = create_acp_room(&fixture.host, "room-a", "acp-ordinary").await;
    let (room_b, sid_b) = create_acp_room(&fixture.host, "room-b", "acp-ordinary").await;
    fixture.policy.exclusions_by_session.lock().unwrap().insert(
        sid_a.clone(),
        vec!["exact_secret".to_owned(), "foo_*".to_owned()],
    );
    let (_, url_a, auth_a) = run_managed_turn(&mut fixture, dir.path(), &room_a, &sid_a, "hi a").await;
    let (_, url_b, auth_b) = run_managed_turn(&mut fixture, dir.path(), &room_b, &sid_b, "hi b").await;

    let mut rx_a = fixture.transport.enqueue(probe_frames());
    let reply_a = post_mcp_code_exec(&url_a, &auth_a).await;
    assert_eq!(reply_a["result"]["isError"], false, "{reply_a}");
    let frames_a = collect_frames(&mut rx_a).await;
    let HostFrame::ToolRes { result: Some(list_val), .. } = &frames_a[0] else {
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
    assert_tool_res_ok(&frames_a, "allowed", "ok:allowed_tool");
    assert_tool_res_err(&frames_a, "exact", "tool_excluded");
    assert_tool_res_err(&frames_a, "prefix", "tool_excluded");
    assert_tool_res_err(&frames_a, "recursive", "tool_excluded");

    let mut rx_b = fixture.transport.enqueue(probe_frames());
    let reply_b = post_mcp_code_exec(&url_b, &auth_b).await;
    assert_eq!(reply_b["result"]["isError"], false, "{reply_b}");
    let frames_b = collect_frames(&mut rx_b).await;
    assert_tool_res_ok(&frames_b, "allowed", "ok:allowed_tool");
    assert_tool_res_ok(&frames_b, "exact", "ok:exact_secret");
    assert_tool_res_ok(&frames_b, "prefix", "ok:foo_alpha");
    assert_tool_res_err(&frames_b, "recursive", "tool_excluded");

    let idle_acp = invoke_code_exec_direct(&fixture.host, &sid_a).await;
    assert!(!idle_acp.ok && idle_acp.summary == "error [acp_policy_unavailable]", "{idle_acp:?}");
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_detached_run_keeps_old_policy_after_account_registration_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    upsert_account(&fixture.host, "agy-b", "antigravity").await;
    let (room_id, sid) = create_acp_room(&fixture.host, "detach-room", "acp-ordinary").await;
    set_policy(&fixture, &sid, &["exact_secret"]);
    let (_, url_1, auth_1) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "turn 1").await;

    let (tx_1, mut rx_1, opened_1) = fixture.transport.enqueue_live();
    let auth_1_clone = auth_1.clone();
    let detached_call = tokio::spawn(async move { post_mcp_code_exec(&url_1, &auth_1_clone).await });
    tokio::time::timeout(Duration::from_secs(5), opened_1)
        .await
        .expect("timed out waiting for stream 1 open")
        .unwrap();

    call_svc(&fixture.host, ROOMS, "owner_set_paused", json!({ "room_id": room_id, "paused": true })).await;
    call_svc(&fixture.host, ROOMS, "owner_post", json!({ "room_id": room_id, "text": "detach now" })).await;
    let detached_reply = tokio::time::timeout(Duration::from_secs(10), detached_call)
        .await
        .expect("timed out waiting for detached MCP return")
        .unwrap();
    assert_eq!(detached_reply["result"]["isError"], false, "{detached_reply}");

    set_policy(&fixture, &sid, &["foo_*"]);
    std::fs::write(dir.path().join("quota-once"), "1").unwrap();
    call_svc(&fixture.host, ROOMS, "owner_set_paused", json!({ "room_id": room_id, "paused": false })).await;
    let settled_2 = wait_final_settle(&mut fixture, &sid).await;
    assert_eq!(settled_2["outcome"], "completed", "{settled_2}");
    let (url_2, auth_2) = latest_mcp_creds(dir.path(), &sid);
    assert_ne!(auth_1, auth_2);

    tx_1.send(tool_call_frame("old_exact", "exact_secret")).unwrap();
    tx_1.send(tool_call_frame("old_foo", "foo_alpha")).unwrap();
    let old_frames = vec![recv_frame(&mut rx_1).await, recv_frame(&mut rx_1).await];
    assert_tool_res_err(&old_frames, "old_exact", "tool_excluded");
    assert_tool_res_ok(&old_frames, "old_foo", "ok:foo_alpha");

    let mut rx_2 = fixture.transport.enqueue(probe_frames());
    let reply_2 = post_mcp_code_exec(&url_2, &auth_2).await;
    assert_eq!(reply_2["result"]["isError"], false, "{reply_2}");
    let new_frames = collect_frames(&mut rx_2).await;
    assert_tool_res_ok(&new_frames, "exact", "ok:exact_secret");
    assert_tool_res_err(&new_frames, "prefix", "tool_excluded");

    tx_1.send(SandboxFrame::Exit { code: 0, output_truncated: false }).unwrap();
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_managed_ordinary_to_narrow_flip_refuses_in_flight_then_reopens_with_new_policy() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "flip-room", "acp-ordinary").await;
    set_policy(&fixture, &sid, &["exact_secret"]);
    let (_, url_ord, auth_ord) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "ordinary").await;

    let (tx_ord, mut rx_ord, opened_ord) = fixture.transport.enqueue_live();
    let auth_ord_clone = auth_ord.clone();
    let held_call = tokio::spawn(async move { post_mcp_code_exec(&url_ord, &auth_ord_clone).await });
    tokio::time::timeout(Duration::from_secs(5), opened_ord)
        .await
        .expect("timed out waiting for ordinary stream open")
        .unwrap();

    call_svc(&fixture.host, ROOMS, "owner_set_profile", json!({ "room_id": room_id, "session_id": sid, "profile": "acp-narrow" })).await;
    let (failed_settle, _, _) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "flip while held").await;
    assert_eq!(failed_settle["outcome"], "failed", "{failed_settle}");
    assert!(
        failed_settle["error"]
            .as_str()
            .is_some_and(|e| e.contains("current provider is running work")
                || e.contains("CLI work is still in flight")),
        "{failed_settle}"
    );

    tx_ord.send(tool_call_frame("ord_exact", "exact_secret")).unwrap();
    assert_tool_res_err(&[recv_frame(&mut rx_ord).await], "ord_exact", "tool_excluded");
    tx_ord.send(SandboxFrame::Exit { code: 0, output_truncated: false }).unwrap();
    let held_reply = tokio::time::timeout(Duration::from_secs(5), held_call).await.unwrap().unwrap();
    assert_eq!(held_reply["result"]["isError"], false, "{held_reply}");

    set_policy(&fixture, &sid, &["foo_*"]);
    let (narrow_settle, url_narrow, auth_narrow) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "reopen narrow").await;
    assert_eq!(narrow_settle["outcome"], "completed", "{narrow_settle}");
    assert_ne!(auth_ord, auth_narrow);

    let list_res = post_mcp(&url_narrow, &auth_narrow, json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/list" })).await;
    let declared: Vec<&str> = list_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(declared, vec!["code_exec"]);

    let mut rx_narrow = fixture.transport.enqueue(probe_frames());
    let reply_narrow = post_mcp_code_exec(&url_narrow, &auth_narrow).await;
    assert_eq!(reply_narrow["result"]["isError"], false, "{reply_narrow}");
    let narrow_frames = collect_frames(&mut rx_narrow).await;
    assert_tool_res_ok(&narrow_frames, "exact", "ok:exact_secret");
    assert_tool_res_err(&narrow_frames, "prefix", "tool_excluded");
    fixture.host.shutdown().await;
}

async fn post_mcp_tool(url: &str, auth: &str, name: &str) -> Value {
    post_mcp(
        url,
        auth,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": name, "arguments": {} }
        }),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_disable_and_remount_mid_run_denies_before_job_insertion() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "unmount-room", "acp-ordinary").await;
    set_policy(&fixture, &sid, &["exact_secret"]);
    let (_, url, auth) = run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "warm").await;

    let (tool_gate, tool_paused_rx, tool_resume_tx) = PauseGate::new();
    *fixture.policy.tool_pause_gate.lock().unwrap() = Some(tool_gate);
    let (url_tool, auth_tool) = (url.clone(), auth.clone());
    let held_tool = tokio::spawn(async move { post_mcp_tool(&url_tool, &auth_tool, "allowed_tool").await });
    tokio::time::timeout(Duration::from_secs(5), tool_paused_rx).await.unwrap().unwrap();

    let (gate, paused_rx, resume_tx) = PauseGate::new();
    *fixture.policy.pause_gate.lock().unwrap() = Some(gate);
    let mcp_call = tokio::spawn(async move { post_mcp_code_exec(&url, &auth).await });
    tokio::time::timeout(Duration::from_secs(5), paused_rx).await.unwrap().unwrap();

    tokio::time::timeout(
        Duration::from_secs(2),
        fixture.host.kernel.unload(dyna_acp_providers::ID),
    )
    .await
    .expect("unmount must not block on held unrelated tool")
    .unwrap();

    resume_tx.send(()).unwrap();
    let mcp_reply = tokio::time::timeout(Duration::from_secs(5), mcp_call).await.unwrap().unwrap();
    assert_eq!(mcp_reply["result"]["isError"], true, "{mcp_reply}");
    tool_resume_tx.send(()).unwrap();
    let tool_reply = tokio::time::timeout(Duration::from_secs(5), held_tool).await.unwrap().unwrap();
    assert_eq!(tool_reply["result"]["isError"], false, "{tool_reply}");
    assert_eq!(job_count(&fixture.host, &sid).await, 0);

    let while_unloaded = invoke_code_exec_direct(&fixture.host, &sid).await;
    assert_eq!(while_unloaded.summary, "error [acp_policy_unavailable]");
    assert_eq!(job_count(&fixture.host, &sid).await, 0);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = listener.local_addr().unwrap();
    drop(listener);
    let fresh_acp = dyna_acp_providers::DynaAgentCliNativePlugin::new(
        dir.path().to_path_buf(),
        Vec::new(),
        Arc::new(agent_cli_host::AgentCliHost::new()),
        Ok(bind_addr),
    );
    fixture.host.kernel.register_plugin(Arc::new(fresh_acp), Payload::empty()).await.unwrap();
    let binding = call_svc(&fixture.host, dyna_acp_providers::SERVICE, "session_binding", json!({ "session_id": sid })).await;
    assert!(binding.is_object(), "{binding}");
    let after_remount = invoke_code_exec_direct(&fixture.host, &sid).await;
    assert_eq!(after_remount.summary, "error [acp_policy_unavailable]");
    assert_eq!(job_count(&fixture.host, &sid).await, 0);
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unmanaged_acp_session_enforces_exclusions_and_denies_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = setup_pr2_host(dir.path()).await;
    let sid = "ses_unmanaged_acp";
    set_policy(&fixture, sid, &["exact_secret", "foo_*"]);
    call_svc(
        &fixture.host,
        dyna_acp_providers::SERVICE,
        "run_external_turn",
        json!({
            "session_id": sid,
            "turn_id": 1,
            "prompt": "unmanaged",
            "images": [],
            "system_prompt": null,
            "model_config": { "provider": "antigravity", "model": "gemini-3-pro", "account_id": "agy-a" },
        }),
    )
    .await;
    let (url, auth) = latest_mcp_creds(dir.path(), sid);

    let mut rx = fixture.transport.enqueue(probe_frames());
    let reply = post_mcp_code_exec(&url, &auth).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let frames = collect_frames(&mut rx).await;
    assert_tool_res_ok(&frames, "allowed", "ok:allowed_tool");
    assert_tool_res_err(&frames, "exact", "tool_excluded");
    assert_tool_res_err(&frames, "prefix", "tool_excluded");
    assert_tool_res_err(&frames, "recursive", "tool_excluded");

    let idle = invoke_code_exec_direct(&fixture.host, sid).await;
    assert_eq!(idle.summary, "error [acp_policy_unavailable]");
    let unknown = invoke_code_exec_direct(&fixture.host, "ses_never_registered").await;
    assert_eq!(unknown.summary, "error [acp_policy_unavailable]");
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_adapter_native_only_runs_js_code_exec_without_rooms_or_acp() {
    let (kernel, _) = nacho_host_local::boot_full_kernel_with_options(None, true)
        .await
        .unwrap();
    let _ = kernel.unload("nacho.compute.local").await;
    let transport = MultiRunTransport::new();
    let (settles_tx, _) = mpsc::unbounded_channel();
    let policy = Arc::new(PolicyAndToolsPlugin {
        exclusions_by_session: Arc::new(Mutex::new(HashMap::new())),
        policy_override: Arc::new(Mutex::new(None)),
        pause_gate: Mutex::new(None),
        pre_invoke_gate: Mutex::new(None),
        tool_pause_gate: Mutex::new(None),
        settles_tx,
    });
    for plugin in [
        Arc::new(ConfigurableCompute::new()) as Arc<dyn PluginInstance>,
        policy as Arc<dyn PluginInstance>,
        Arc::new(dyna_session_adapter::SessionAdapterNativePlugin::new())
            as Arc<dyn PluginInstance>,
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(
            Arc::clone(&transport) as Arc<dyn BoxedStreamTransport>,
        )) as Arc<dyn PluginInstance>,
    ] {
        kernel.register_plugin(plugin, Payload::empty()).await.unwrap();
    }

    let mut rx = transport.enqueue(probe_frames());
    let res: InvokeToolRes = kernel
        .call_service(
            services::TOOLS,
            "invoke",
            Payload::json(&InvokeToolReq {
                session_id: "ses_stock_native".to_owned(),
                tool_name: "code_exec".to_owned(),
                arguments: json!({ "code": "return 1;", "description": "native", "language": "js" }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res.ok, "{res:?}");
    let frames = collect_frames(&mut rx).await;
    assert_tool_res_ok(&frames, "allowed", "ok:allowed_tool");
    assert_tool_res_ok(&frames, "exact", "ok:exact_secret");
    assert_tool_res_ok(&frames, "prefix", "ok:foo_alpha");
    assert_tool_res_err(&frames, "recursive", "tool_excluded");
}

async fn mount_working_acp_replacement(
    host: &DynachoHost,
    dir: &Path,
) -> oneshot::Sender<()> {
    let binary = dir.join("fake-acp");
    let data_dir = dir.join("agent-cli");
    let overrides = dyna_acp_providers::VendorBinaryOverrides {
        agy_binary: Some(binary.clone()),
        vibe_binary: Some(binary),
        ..dyna_acp_providers::VendorBinaryOverrides::default()
    };
    let vendors = dyna_acp_providers::default_vendors(&data_dir, &overrides);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = listener.local_addr().unwrap();
    let plugin = Arc::new(
        dyna_acp_providers::DynaAgentCliNativePlugin::new(
            data_dir.clone(),
            vendors,
            Arc::new(agent_cli_host::AgentCliHost::new()),
            Ok(bind_addr),
        )
        .with_required_rooms_admission(),
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let router = Arc::clone(&plugin).sandbox_mcp_router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    host.kernel
        .register_plugin(
            plugin,
            Payload::json(&json!({ "data_dir": data_dir })).unwrap(),
        )
        .await
        .unwrap();
    shutdown_tx
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_remount_delayed_launch_uses_current_policy_b_when_bound() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "remount-policy-room", "acp-ordinary").await;
    set_policy(&fixture, &sid, &["exact_secret"]);
    let (_, url_a, auth_a) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "turn A").await;

    let (gate, paused_rx, resume_tx) = PauseGate::new();
    *fixture.policy.pre_invoke_gate.lock().unwrap() = Some(gate);
    let old_call = tokio::spawn(async move { post_mcp_code_exec(&url_a, &auth_a).await });
    tokio::time::timeout(Duration::from_secs(5), paused_rx).await.unwrap().unwrap();

    fixture.host.kernel.unload(dyna_acp_providers::ID).await.unwrap();
    assert_eq!(job_count(&fixture.host, &sid).await, 0);

    let mcp_shutdown = mount_working_acp_replacement(&fixture.host, dir.path()).await;
    upsert_account(&fixture.host, "agy-a", "antigravity").await;
    let unbound = invoke_code_exec_direct(&fixture.host, &sid).await;
    assert_eq!(unbound.summary, "error [acp_policy_unavailable]");
    assert_eq!(job_count(&fixture.host, &sid).await, 0);

    set_policy(&fixture, &sid, &["foo_*"]);
    let (settled_b, url_b, auth_b) =
        run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "turn B").await;
    assert_eq!(settled_b["outcome"], "completed", "{settled_b}");

    let (tool_gate, tool_paused_rx, tool_resume_tx) = PauseGate::new();
    *fixture.policy.tool_pause_gate.lock().unwrap() = Some(tool_gate);
    let held_b = tokio::spawn(async move { post_mcp_tool(&url_b, &auth_b, "allowed_tool").await });
    tokio::time::timeout(Duration::from_secs(5), tool_paused_rx).await.unwrap().unwrap();

    let mut rx_delayed = fixture.transport.enqueue(probe_frames());
    resume_tx.send(()).unwrap();
    let delayed_reply = tokio::time::timeout(Duration::from_secs(5), old_call).await.unwrap().unwrap();
    assert_eq!(delayed_reply["result"]["isError"], false, "{delayed_reply}");
    let frames = collect_frames(&mut rx_delayed).await;
    assert_tool_res_ok(&frames, "allowed", "ok:allowed_tool");
    assert_tool_res_ok(&frames, "exact", "ok:exact_secret");
    assert_tool_res_err(&frames, "prefix", "tool_excluded");
    assert_tool_res_err(&frames, "recursive", "tool_excluded");

    tool_resume_tx.send(()).unwrap();
    let held_reply = tokio::time::timeout(Duration::from_secs(5), held_b).await.unwrap().unwrap();
    assert_eq!(held_reply["result"]["isError"], false, "{held_reply}");
    let _ = mcp_shutdown.send(());
    fixture.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_incomplete_or_error_policy_reply_refuses_before_job_insertion() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = setup_pr2_host(dir.path()).await;
    let (room_id, sid) = create_acp_room(&fixture.host, "bad-reply-room", "acp-ordinary").await;
    let (_, url, auth) = run_managed_turn(&mut fixture, dir.path(), &room_id, &sid, "warm").await;

    let cases: [Result<Value, KernelError>; 3] = [
        Ok(json!({ "session_id": sid, "status": "bound" })),
        Ok(json!({ "session_id": sid })),
        Err(KernelError::plugin("policy_hook_failed", "boom")),
    ];
    for case in cases {
        *fixture.policy.policy_override.lock().unwrap() = Some(case);
        let reply = post_mcp_code_exec(&url, &auth).await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(job_count(&fixture.host, &sid).await, 0);
    }
    fixture.host.shutdown().await;
}
