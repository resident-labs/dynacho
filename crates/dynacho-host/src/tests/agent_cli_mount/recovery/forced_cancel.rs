use nacho_contracts::services;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};

use super::*;

const SERVICE: &str = "service.test_held_ordinary_tool";
const TOOL: &str = "fixture_held_read";
const STOPPED_PROMPT: &str = "Hold this turn, marker Force-Cancel-94.";
const UNCONFIRMED_PROMPT: &str = "Do not acknowledge this prompt, marker Unconfirmed-Stop-93.";
const FOLLOW_UP: &str = "Read the next marker Follow-Up-29.";
const LIMIT: Duration = Duration::from_secs(25);

#[derive(Default)]
struct HeldRead {
    entered: Notify,
    release: Notify,
}

impl PluginInstance for HeldRead {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.held-ordinary-tool".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE)?;
            ctx.call_service(services::TOOLS, "register_tool", Payload::json(&json!({
                "plugin_id": self.describe().id,
                "service": SERVICE,
                "def": {"name": TOOL, "description": "Wait for the held fixture read.", "parameters": {"type":"object"}},
            }))?).await?;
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
            assert_eq!((service, method), (SERVICE, "invoke_tool"));
            let input: Value = input.parse_json()?;
            assert_eq!(input["tool_name"], TOOL);
            self.entered.notify_one();
            self.release.notified().await;
            Payload::json(&json!({"marker": "held read finished"}))
        })
    }
}

async fn dm(host: &DynachoHost, room: &str, sid: &str, text: &str) {
    call(
        &host.kernel,
        ROOMS,
        "owner_dm",
        json!({
            "room_id": room, "session_id": sid, "text": text,
        }),
    )
    .await;
}

async fn native_binding(host: &DynachoHost, sid: &str) -> SessionBindingRes {
    serde_json::from_value(
        call(
            &host.kernel,
            dyna_acp_providers::SERVICE,
            SESSION_BINDING,
            json!({"session_id": sid}),
        )
        .await,
    )
    .unwrap()
}

async fn mcp(descriptor: &Value, method: &str, params: Value) -> (u16, Value) {
    let response = wreq::Client::new()
        .post(descriptor["url"].as_str().unwrap())
        .header(
            "authorization",
            descriptor["headers"][0]["value"].as_str().unwrap(),
        )
        .header("content-type", "application/json")
        .body(
            serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}))
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (
        status,
        serde_json::from_slice(&response.bytes().await.unwrap()).unwrap(),
    )
}

fn frames_by<'a>(frames: &'a [Value], method: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter(|frame| frame["method"] == method)
        .collect()
}

#[tokio::test]
async fn ordinary_acp_follows_an_accepted_forced_cancel_with_held_mcp() {
    ordinary_follow_up(STOPPED_PROMPT, PromptOutcome::Accepted).await;
}

#[tokio::test]
async fn ordinary_acp_follows_an_unconfirmed_forced_cancel_with_held_mcp() {
    ordinary_follow_up(UNCONFIRMED_PROMPT, PromptOutcome::Uncertain).await;
}

async fn ordinary_follow_up(stopped_prompt: &str, prompt_outcome: PromptOutcome) {
    let dir = tempfile::tempdir().unwrap();
    let (host, read, mut rx, room) = mount_with_held_read(dir.path()).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let sid = room["root_session"]["id"].as_str().unwrap();
    dm(&host, room_id, sid, stopped_prompt).await;
    let prior = wait_for_held_prompt(&host, dir.path(), sid, prompt_outcome).await;
    let (old, rpc) = hold_ordinary_read(&read, dir.path(), sid).await;
    let detached = force_stop(&host, &mut rx, sid).await;
    assert_eq!(detached.owner, prior.owner);
    assert!(
        !rpc.is_finished(),
        "old request must outlive the killed ACP peer"
    );
    assert_eq!(mcp(&old, "ping", Value::Null).await.0, 200);

    let frames = replace_after_held_read(&host, dir.path(), &mut rx, (room_id, sid), (&read, rpc)).await;
    let current = replacement_descriptor(&frames, stopped_prompt, prompt_outcome);
    assert_bearer_replaced(&old, current).await;
    assert!(rx.try_recv().is_err());
    host.shutdown().await;
}

async fn replace_after_held_read(
    host: &DynachoHost,
    dir: &std::path::Path,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    ids: (&str, &str),
    (read, rpc): (&HeldRead, tokio::task::JoinHandle<(u16, Value)>),
) -> Vec<Value> {
    assert_follow_up_refused_while_held(host, rx, ids, &rpc).await;
    finish_held_read(read, rpc).await;
    follow_up_after_release(host, dir, rx, ids).await
}

async fn mount_with_held_read(
    dir: &std::path::Path,
) -> (
    DynachoHost,
    Arc<HeldRead>,
    mpsc::UnboundedReceiver<Value>,
    Value,
) {
    let host = boot_with_fake_cli(dir, include_str!("forced_cancel/peer.sh")).await;
    let read = Arc::new(HeldRead::default());
    host.kernel
        .register_plugin(read.clone(), Payload::empty())
        .await
        .unwrap();
    let rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    (host, read, rx, room)
}

async fn assert_follow_up_refused_while_held(
    host: &DynachoHost,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    (room_id, sid): (&str, &str),
    rpc: &tokio::task::JoinHandle<(u16, Value)>,
) {
    dm(host, room_id, sid, "Blocked while MCP call is held.").await;
    let blocked = next_settle(rx).await;
    assert!(
        !rpc.is_finished(),
        "held request must remain live while replacement is refused"
    );
    assert_eq!(blocked["outcome"], "failed", "{blocked}");
    assert_eq!(blocked["error"], "CLI work is still in flight.", "{blocked}");
}

async fn follow_up_after_release(
    host: &DynachoHost,
    dir: &std::path::Path,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    (room_id, sid): (&str, &str),
) -> Vec<Value> {
    dm(host, room_id, sid, FOLLOW_UP).await;
    let follow_up = next_settle(rx).await;
    let frames = wire_requests(dir);
    assert_eq!(follow_up["outcome"], "completed", "{follow_up}");
    frames
}

async fn hold_ordinary_read(
    read: &HeldRead,
    dir: &std::path::Path,
    sid: &str,
) -> (Value, tokio::task::JoinHandle<(u16, Value)>) {
    let first = wire_requests(dir);
    let old = frames_by(&first, "session/new")[0]["params"]["mcpServers"][0].clone();
    assert!(
        old["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/mcp/{sid}/sandbox"))
    );
    let authorized = old.clone();
    let rpc = tokio::spawn(async move {
        mcp(
            &authorized,
            "tools/call",
            json!({"name": TOOL, "arguments": {}}),
        )
        .await
    });
    timeout(LIMIT, read.entered.notified())
        .await
        .expect("ordinary MCP call did not enter the tool");

    (old, rpc)
}

async fn force_stop(
    host: &DynachoHost,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    sid: &str,
) -> SessionBindingRes {
    let started = Instant::now();
    timeout(
        LIMIT,
        call(
            &host.kernel,
            services::LOOP,
            "cancel_turn",
            json!({"session_id": sid}),
        ),
    )
    .await
    .expect("forced cancel did not finish");
    assert!(
        started.elapsed() >= Duration::from_secs(14),
        "cancel did not take the forced timeout path"
    );
    let stopped = next_settle(rx).await;
    assert_eq!(stopped["session_id"], sid);
    assert_eq!(stopped["outcome"], "stopped", "{stopped}");
    let detached = native_binding(host, sid).await;
    assert!(!detached.in_flight);
    detached
}

async fn assert_bearer_replaced(old: &Value, current: &Value) {
    assert_eq!(old["url"], current["url"]);
    assert!(
        old["headers"] != current["headers"],
        "bearer did not rotate"
    );
    assert_eq!(mcp(old, "ping", Value::Null).await.0, 401);
    assert_eq!(mcp(current, "ping", Value::Null).await.0, 200);
}

async fn finish_held_read(read: &HeldRead, rpc: tokio::task::JoinHandle<(u16, Value)>) {
    read.release.notify_one();
    let (status, reply) = timeout(LIMIT, rpc).await.unwrap().unwrap();
    assert_eq!(status, 200);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("held read finished")
    );
}

async fn wait_for_held_prompt(
    host: &DynachoHost,
    dir: &std::path::Path,
    sid: &str,
    expected: PromptOutcome,
) -> SessionBindingRes {
    let seen_prompt = dir.join("seen-prompt");
    timeout(LIMIT, async {
        loop {
            let binding = native_binding(host, sid).await;
            if seen_prompt.exists()
                && binding.in_flight
                && binding
                    .last_prompt
                    .as_ref()
                    .is_some_and(|p| p.outcome == expected)
            {
                break binding;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture did not reach the expected prompt state")
}

fn replacement_descriptor<'a>(
    frames: &'a [Value],
    stopped_prompt: &str,
    outcome: PromptOutcome,
) -> &'a Value {
    let prompts = frames_by(frames, "session/prompt");
    let resumes = frames_by(frames, "session/resume");
    let launches = frames_by(frames, "session/new");
    assert_eq!(frames_by(frames, "session/cancel").len(), 1);
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompt_text(prompts[0]).matches(stopped_prompt).count(), 1);
    let follow_up = prompt_text(prompts[1]);
    assert_eq!(follow_up.matches(FOLLOW_UP).count(), 1);
    if outcome == PromptOutcome::Accepted {
        assert_eq!(launches.len(), 1);
        assert_eq!(resumes.len(), 1);
        assert_eq!(prompts[1]["params"]["sessionId"], "forced-cancel-owner");
        assert!(!follow_up.contains(stopped_prompt));
        &resumes[0]["params"]["mcpServers"][0]
    } else {
        assert_eq!(launches.len(), 2);
        assert!(resumes.is_empty());
        assert_eq!(prompts[1]["params"]["sessionId"], "forced-cancel-fresh");
        let (_, current) = handoff_parts(prompts[1]);
        assert_eq!(current.split_once("\n\n").unwrap().1, FOLLOW_UP);
        &launches[1]["params"]["mcpServers"][0]
    }
}
