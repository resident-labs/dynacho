use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::{PromptOutcome, SESSION_BINDING, SessionBindingRes};
use dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
use nacho_contracts::tools::InvokeToolRes;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, PluginInstance};
use tokio::sync::mpsc;

use super::*;
use crate::tests::{ACTIVITY_SENTINEL, append_activity_sentinel};

mod forced_cancel;
mod late_dm;
mod steer_history;

pub(super) const ROOMS: &str = "service.dyna_rooms";
const PROVIDER: &str = "antigravity";
const ACCOUNT: &str = "native-recovery-fixture-account";
const OLD_MODEL: &str = "gemini-3-pro";
const NEW_MODEL: &str = "gemini-2.5-flash";
const HISTORY_INPUT: &str = "Remember that the fixture's project is called Marigold.";
const HISTORY_ANSWER: &str = "The project is Marigold.";
const SWITCH_INPUT: &str = "Review what we know on the newly selected model.";
const RECOVERED_ANSWER: &str = "Recovered using the new handle.";
const UNCERTAIN_INPUT: &str = "The uncertain prompt has marker Orchard-19.";
const NEXT_INPUT: &str = "Here is a new request with marker Basalt-21.";

const CLI: &str = r#"#!/bin/sh
root=${0%/*}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/acp-wire.jsonl"
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*)
            result='{"protocolVersion":1}' ;;
        *'"method":"session/new"'*)
            if [ -f "$root/first-handle" ]; then
                result='{"sessionId":"fresh"}'
            else
                : > "$root/first-handle"
                result='{"sessionId":"original"}'
            fi ;;
        *'"method":"session/resume"'*'"sessionId":"original"'*)
            result='{}' ;;
        *'"method":"session/set_config_option"'*'"sessionId":"original"'*'"value":"gemini-2.5-flash"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Cannot switch the original handle"}}\n' "$id"
            continue ;;
        *'"method":"session/set_config_option"'*)
            result='{}' ;;
        *'"method":"session/prompt"'*)
            case "$line" in
                *'"sessionId":"original"'*Orchard-19*|*Orchard-19*'"sessionId":"original"'*)
                    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":503,"message":"Fixture transient HTTP 503"}}\n' "$id"
                    continue ;;
                *'"sessionId":"original"'*) sid=original; answer='The project is Marigold.' ;;
                *) sid=fresh; answer='Recovered using the new handle.' ;;
            esac
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$sid" "$answer"
            result='{"stopReason":"end_turn"}' ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Unexpected fixture method"}}\n' "$id"
            continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

struct Settles(mpsc::UnboundedSender<Value>);

impl PluginInstance for Settles {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.native-recovery-settles".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        _: &'a str,
        event: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = self.0.send(event.parse_json()?);
            Ok(())
        })
    }
}

#[tokio::test]
async fn rooms_recovers_an_unsupported_native_switch_on_a_separate_wake() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), CLI).await;
    let mut rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let session_id = room["root_session"]["id"].as_str().unwrap();
    post(&host.kernel, room_id, HISTORY_INPUT).await;
    let first = next_settle(&mut rx).await;
    assert_eq!(first["session_id"], session_id);
    assert_eq!(first["outcome"], "completed", "{first}");
    assert_eq!(first["final_text"], HISTORY_ANSWER);
    append_activity_sentinel(&host.kernel, session_id).await;

    call(
        &host.kernel,
        ROOMS,
        "owner_set_profile",
        json!({
            "room_id": room_id, "session_id": session_id, "profile": "recovery-new"
        }),
    )
    .await;
    post(&host.kernel, room_id, SWITCH_INPUT).await;
    let settlements = [next_settle(&mut rx).await, next_settle(&mut rx).await];
    assert_recovery_settles(settlements, &first);
    assert!(rx.try_recv().is_err());
    assert_wire(dir.path());
    host.shutdown().await;
}

#[tokio::test]
async fn activity_stays_off_acp_wire_on_warm_turn_and_native_resume() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), CLI).await;
    let mut rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let session_id = room["root_session"]["id"].as_str().unwrap();
    post(&host.kernel, room_id, HISTORY_INPUT).await;
    assert_eq!(next_settle(&mut rx).await["outcome"], "completed");
    append_activity_sentinel(&host.kernel, session_id).await;
    post(&host.kernel, room_id, "Warm follow-up").await;
    assert_eq!(next_settle(&mut rx).await["outcome"], "completed");
    let warm = wire_requests(dir.path());
    let [_, follow_up] = two_wire_prompts(&warm);
    assert_eq!(follow_up["params"]["sessionId"], "original");
    assert!(prompt_text(follow_up).contains("Warm follow-up"));
    assert!(!warm.iter().any(|frame| frame["method"] == "session/resume"));
    host.shutdown().await;
    drop(host);

    let host = boot_with_fake_cli(dir.path(), CLI).await;
    upsert_account(&host, ACCOUNT, PROVIDER).await;
    let mut rx = subscribe_settlements(&host).await;
    post(&host.kernel, room_id, NEXT_INPUT).await;
    let settled = next_settle(&mut rx).await;
    assert_eq!(settled["outcome"], "completed", "{settled}");
    let frames = wire_requests(dir.path());
    let restarted = &frames[warm.len()..];
    assert!(
        !restarted
            .iter()
            .any(|frame| frame["method"] == "session/new")
    );
    let resume = restarted
        .iter()
        .find(|frame| frame["method"] == "session/resume")
        .unwrap();
    assert_eq!(resume["params"]["sessionId"], "original");
    let prompt = restarted.last().unwrap();
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["sessionId"], "original");
    assert!(prompt_text(prompt).contains(NEXT_INPUT));
    assert!(
        frames
            .iter()
            .all(|frame| !frame.to_string().contains(ACTIVITY_SENTINEL))
    );
    host.shutdown().await;
}

#[tokio::test]
async fn rooms_does_not_replay_an_uncertain_prompt_when_the_owner_posts_again() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), CLI).await;
    let mut rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let session_id = room["root_session"]["id"].as_str().unwrap();

    call(
        &host.kernel,
        ROOMS,
        "owner_dm",
        json!({"room_id": room_id, "session_id": session_id, "text": UNCERTAIN_INPUT}),
    )
    .await;
    let failed = next_settle(&mut rx).await;
    assert_eq!(failed["session_id"], session_id);
    assert_eq!(failed["outcome"], "failed", "{failed}");
    let failure = failed["error"].as_str().unwrap();
    assert!(failure.contains("Fixture transient HTTP 503"));
    let binding: SessionBindingRes = serde_json::from_value(
        call(
            &host.kernel,
            dyna_acp_providers::SERVICE,
            SESSION_BINDING,
            json!({"session_id": session_id}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        binding.last_prompt.unwrap().outcome,
        PromptOutcome::Uncertain
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .is_err()
    );
    let before = wire_requests(dir.path());
    assert_eq!(before.len(), 4);
    assert_eq!(before[3]["method"], "session/prompt");
    assert!(prompt_text(&before[3]).contains(UNCERTAIN_INPUT));

    post(&host.kernel, room_id, NEXT_INPUT).await;
    let completed = next_settle(&mut rx).await;
    assert_eq!(completed["session_id"], session_id);
    assert_ne!(completed["turn_id"], failed["turn_id"]);
    assert_eq!(completed["outcome"], "completed", "{completed}");
    assert_eq!(completed["final_text"], RECOVERED_ANSWER);
    assert_uncertain_wire(dir.path());
    assert_owner_replies(&host.kernel, room_id, session_id, failure).await;
    assert!(rx.try_recv().is_err());
    host.shutdown().await;
}

#[tokio::test]
async fn clearing_rooms_context_starts_a_fresh_native_conversation_without_history() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_cli(dir.path(), CLI).await;
    let mut rx = subscribe_settlements(&host).await;
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let session_id = room["root_session"]["id"].as_str().unwrap();
    post(&host.kernel, room_id, HISTORY_INPUT).await;
    let first = next_settle(&mut rx).await;
    assert_eq!(first["session_id"], session_id);
    assert_eq!(first["outcome"], "completed", "{first}");
    assert_eq!(first["final_text"], HISTORY_ANSWER);

    let clear = call(
        &host.kernel,
        ROOMS,
        "clear_context",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(clear["found"], true);
    assert!(
        clear["error"].is_null() && clear["banner"].is_string(),
        "{clear}"
    );
    post(&host.kernel, room_id, NEXT_INPUT).await;
    let next = next_settle(&mut rx).await;
    assert_eq!(next["session_id"], session_id);
    assert_ne!(next["turn_id"], first["turn_id"]);
    assert_eq!(next["outcome"], "completed", "{next}");
    assert_eq!(next["final_text"], RECOVERED_ANSWER);
    let frames = wire_requests(dir.path());
    let [old, fresh] = two_wire_prompts(&frames);
    assert_eq!(old["params"]["sessionId"], "original");
    assert_eq!(fresh["params"]["sessionId"], "fresh");
    assert_eq!(prompt_text(old).matches(HISTORY_INPUT).count(), 1);
    let fresh_text = prompt_text(fresh);
    assert_eq!(fresh_text.matches(NEXT_INPUT).count(), 1);
    for cleared in [HISTORY_INPUT, HISTORY_ANSWER, "Provider context handoff."] {
        assert!(!fresh_text.contains(cleared), "{fresh_text}");
    }
    assert!(rx.try_recv().is_err());
    host.shutdown().await;
}

async fn assert_owner_replies(kernel: &Kernel, room_id: &str, session_id: &str, failure: &str) {
    let feed = call(kernel, ROOMS, "read_feed", json!({"room_id": room_id})).await;
    let replies: Vec<_> = feed
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["from"]["session"] == session_id)
        .collect();
    let [dm, feed] = replies.as_slice() else {
        panic!("expected one DM failure reply and one feed reply: {replies:?}");
    };
    assert_eq!(
        dm["post"]["home"],
        json!({"kind": "dm", "session": session_id})
    );
    assert_eq!(dm["post"]["text"], format!("turn failed: {failure}"));
    assert_eq!(feed["post"]["home"], json!({"kind": "feed"}));
    assert_eq!(feed["post"]["text"], RECOVERED_ANSWER);
}

pub(super) async fn subscribe_settlements(host: &DynachoHost) -> mpsc::UnboundedReceiver<Value> {
    let (tx, rx) = mpsc::unbounded_channel();
    host.kernel
        .register_plugin(Arc::new(Settles(tx)), Payload::empty())
        .await
        .unwrap();
    rx
}

async fn create_room(host: &DynachoHost) -> Value {
    upsert_account(host, ACCOUNT, PROVIDER).await;
    for (name, model) in [("recovery-old", OLD_MODEL), ("recovery-new", NEW_MODEL)] {
        call(
            &host.kernel,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {"name": name, "provider": PROVIDER, "model": model, "codemode_only": false}
            }),
        )
        .await;
    }
    call(
        &host.kernel,
        ROOMS,
        "create_room",
        json!({
            "name": "Native recovery fixture", "root_profile": "recovery-old", "root_host": "local"
        }),
    )
    .await
}

pub(super) async fn call(kernel: &Kernel, service: &str, method: &str, body: Value) -> Value {
    kernel
        .call_service(service, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|err| panic!("{service}/{method}: {err}"))
        .parse_json()
        .unwrap()
}

async fn post(kernel: &Kernel, room: &str, text: &str) {
    call(
        kernel,
        ROOMS,
        "owner_post",
        json!({"room_id": room, "text": text}),
    )
    .await;
}

pub(super) async fn next_settle(rx: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("Rooms did not settle")
        .unwrap()
}

fn assert_recovery_settles(settlements: [Value; 2], first: &Value) {
    let failed = settlements
        .iter()
        .find(|event| event["outcome"] == "failed")
        .unwrap();
    let recovered = settlements
        .iter()
        .find(|event| event["outcome"] == "completed")
        .unwrap();
    for event in [failed, recovered] {
        assert_eq!(event["session_id"], first["session_id"]);
        assert_ne!(event["turn_id"], first["turn_id"]);
    }
    assert_ne!(failed["turn_id"], recovered["turn_id"]);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("cannot switch models")
    );
    assert_eq!(recovered["final_text"], RECOVERED_ANSWER);
}

fn assert_wire(dir: &Path) {
    let frames = wire_requests(dir);
    let methods: Vec<_> = frames
        .iter()
        .map(|frame| frame["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/prompt",
            "session/set_config_option",
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/prompt",
        ]
    );
    assert_eq!(
        frames[2]["params"],
        json!({"sessionId":"original", "configId":"model", "value":OLD_MODEL})
    );
    assert_eq!(
        frames[4]["params"],
        json!({"sessionId":"original", "configId":"model", "value":NEW_MODEL})
    );
    assert_eq!(
        frames[7]["params"],
        json!({"sessionId":"fresh", "configId":"model", "value":NEW_MODEL})
    );
    let initial = &frames[3]["params"];
    assert_eq!(initial["sessionId"], "original");
    let initial_text = prompt_text(&frames[3]);
    assert!(initial_text.contains(HISTORY_INPUT));
    assert!(!initial_text.contains(SWITCH_INPUT));
    let fresh = &frames[8]["params"];
    assert_eq!(fresh["sessionId"], "fresh");
    let (history, continuation) = handoff_parts(&frames[8]);
    assert!(history.contains(HISTORY_INPUT));
    assert!(history.contains(HISTORY_ANSWER));
    assert!(!prompt_text(&frames[8]).contains(ACTIVITY_SENTINEL));
    assert_eq!(history.matches(SWITCH_INPUT).count(), 1);
    assert_eq!(continuation, "Continue where you left off.");
}

fn assert_uncertain_wire(dir: &Path) {
    let frames = wire_requests(dir);
    let [original, fresh] = two_wire_prompts(&frames);
    assert_eq!(original["params"]["sessionId"], "original");
    assert_eq!(prompt_text(original).matches(UNCERTAIN_INPUT).count(), 1);
    let dm_frame =
        "[Dyna] From the owner, in your DM. Your final response goes to the owner in your DM.";
    assert!(prompt_text(original).contains(&format!("{dm_frame}\n\n{UNCERTAIN_INPUT}")));
    assert_eq!(fresh["params"]["sessionId"], "fresh");
    let (history, current) = handoff_parts(fresh);
    assert_eq!(history.matches(UNCERTAIN_INPUT).count(), 1);
    assert!(!history.contains(NEXT_INPUT));
    let (frame, input) = current.split_once("\n\n").unwrap();
    assert_eq!(
        frame,
        "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed."
    );
    assert_eq!(input, NEXT_INPUT);
}

fn two_wire_prompts(frames: &[Value]) -> [&Value; 2] {
    let prompts: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect();
    let [original, fresh] = prompts.as_slice() else {
        panic!("expected exactly two wire prompts: {frames:?}");
    };
    [original, fresh]
}

pub(super) fn prompt_text(frame: &Value) -> &str {
    frame["params"]["prompt"][0]["text"].as_str().unwrap()
}

pub(super) fn handoff_parts(frame: &Value) -> (&str, &str) {
    let (history, input) = prompt_text(frame)
        .rsplit_once("\n\nUser message:\n")
        .unwrap();
    assert!(history.contains("Provider context handoff."));
    (history, input)
}

async fn read_history(kernel: &Kernel, sid: &str, arguments: Value) -> Value {
    let reply: InvokeToolRes = serde_json::from_value(
        call(
            kernel,
            ROOMS,
            "invoke_tool",
            json!({
                "session_id": sid, "tool_name": "history", "arguments": arguments
            }),
        )
        .await,
    )
    .unwrap();
    assert!(reply.ok, "{reply:?}");
    serde_json::from_str(&reply.output).unwrap()
}
