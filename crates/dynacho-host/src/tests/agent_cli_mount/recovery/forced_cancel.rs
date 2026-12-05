use nacho_contracts::services;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};

use super::*;

const SERVICE: &str = "service.test_held_ordinary_tool";
const TOOL: &str = "fixture_held_read";
const STOPPED_PROMPT: &str = "Hold this turn, marker Force-Cancel-94.";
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
async fn ordinary_acp_follow_up_after_forced_cancel_with_held_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), include_str!("forced_cancel/peer.sh")).await;
    let read = Arc::new(HeldRead::default());
    host.kernel
        .register_plugin(read.clone(), Payload::empty())
        .await
        .unwrap();
    let mut rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let sid = room["root_session"]["id"].as_str().unwrap();
    dm(&host, room_id, sid, STOPPED_PROMPT).await;
    let accepted = timeout(LIMIT, async {
        loop {
            let binding = native_binding(&host, sid).await;
            if binding.in_flight
                && binding
                    .last_prompt
                    .as_ref()
                    .is_some_and(|p| p.outcome == PromptOutcome::Accepted)
            {
                break binding;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture did not accept its held prompt");
    let first = wire_requests(dir.path());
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
    let stopped = next_settle(&mut rx).await;
    assert_eq!(stopped["session_id"], sid);
    assert_eq!(stopped["final_text"], "Stopped.", "{stopped}");
    let detached = native_binding(&host, sid).await;
    assert_eq!(detached.owner, accepted.owner);
    assert!(!detached.in_flight);
    assert!(
        !rpc.is_finished(),
        "old request must outlive the killed ACP peer"
    );
    assert_eq!(mcp(&old, "ping", Value::Null).await.0, 200);

    dm(&host, room_id, sid, FOLLOW_UP).await;
    let follow_up = next_settle(&mut rx).await;
    let frames = wire_requests(dir.path());
    let prompts = frames_by(&frames, "session/prompt");
    let resumes = frames_by(&frames, "session/resume");
    assert_eq!(frames_by(&frames, "session/new").len(), 1);
    assert_eq!(frames_by(&frames, "session/cancel").len(), 1);
    assert_eq!(prompt_text(prompts[0]).matches(STOPPED_PROMPT).count(), 1);
    assert!(
        !rpc.is_finished(),
        "follow-up must settle while the old request is held"
    );
    if std::env::var_os("DYNACHO_EXPECT_FORCED_CANCEL_BUSY").is_some() {
        assert_eq!(follow_up["outcome"], "failed", "{follow_up}");
        assert!(
            follow_up["error"]
                .as_str()
                .unwrap()
                .contains("CLI work is still in flight"),
            "{follow_up}"
        );
        assert_eq!(prompts.len(), 1);
        assert!(resumes.is_empty());
        assert_eq!(mcp(&old, "ping", Value::Null).await.0, 200);
    } else {
        assert_eq!(follow_up["outcome"], "completed", "{follow_up}");
        assert_eq!(prompts.len(), 2);
        assert_eq!(resumes.len(), 1);
        assert_eq!(resumes[0]["params"]["sessionId"], "forced-cancel-owner");
        assert_eq!(prompt_text(prompts[1]).matches(FOLLOW_UP).count(), 1);
        assert!(!prompt_text(prompts[1]).contains(STOPPED_PROMPT));
        let current = &resumes[0]["params"]["mcpServers"][0];
        assert_eq!(old["url"], current["url"]);
        assert!(
            old["headers"] != current["headers"],
            "bearer did not rotate"
        );
        assert_eq!(mcp(&old, "ping", Value::Null).await.0, 401);
        assert_eq!(mcp(current, "ping", Value::Null).await.0, 200);
    }
    read.release.notify_one();
    let (status, reply) = timeout(LIMIT, rpc).await.unwrap().unwrap();
    assert_eq!(status, 200);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("held read finished")
    );
    assert!(rx.try_recv().is_err());
    host.shutdown().await;
}
