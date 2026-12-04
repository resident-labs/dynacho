use std::sync::Arc;
use std::time::Duration;

use dyna_rooms::TOPIC_SESSION_TURN_SETTLED;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, PluginInstance};
use tokio::sync::mpsc;

use super::*;

const ROOMS: &str = "service.dyna_rooms";
const PROVIDER: &str = "antigravity";
const ACCOUNT: &str = "native-recovery-fixture-account";
const OLD_MODEL: &str = "gemini-3-pro";
const NEW_MODEL: &str = "gemini-2.5-flash";
const HISTORY_INPUT: &str = "Remember that the fixture's project is called Marigold.";
const HISTORY_ANSWER: &str = "The project is Marigold.";
const SWITCH_INPUT: &str = "Review what we know on the newly selected model.";
const RECOVERED_ANSWER: &str = "Recovered using the new handle.";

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
        *'"method":"session/set_config_option"'*'"sessionId":"original"'*'"value":"gemini-2.5-flash"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Cannot switch the original handle"}}\n' "$id"
            continue ;;
        *'"method":"session/set_config_option"'*)
            result='{}' ;;
        *'"method":"session/prompt"'*)
            case "$line" in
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
    let (tx, mut rx) = mpsc::unbounded_channel();
    host.kernel
        .register_plugin(Arc::new(Settles(tx)), Payload::empty())
        .await
        .unwrap();
    let room = create_room(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let session_id = room["root_session"]["id"].as_str().unwrap();
    post(&host.kernel, room_id, HISTORY_INPUT).await;
    let first = next_settle(&mut rx).await;
    assert_eq!(first["session_id"], session_id);
    assert_eq!(first["outcome"], "completed", "{first}");
    assert_eq!(first["final_text"], HISTORY_ANSWER);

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

async fn create_room(host: &DynachoHost) -> Value {
    upsert_account(host, ACCOUNT, PROVIDER).await;
    for (name, model) in [("recovery-old", OLD_MODEL), ("recovery-new", NEW_MODEL)] {
        call(
            &host.kernel,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {"name": name, "provider": PROVIDER, "model": model}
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

async fn call(kernel: &Kernel, service: &str, method: &str, body: Value) -> Value {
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

async fn next_settle(rx: &mut mpsc::UnboundedReceiver<Value>) -> Value {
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
    let initial_text = initial["prompt"][0]["text"].as_str().unwrap();
    assert!(initial_text.contains(HISTORY_INPUT));
    assert!(!initial_text.contains(SWITCH_INPUT));
    let fresh = &frames[8]["params"];
    assert_eq!(fresh["sessionId"], "fresh");
    let (history, continuation) = fresh["prompt"][0]["text"]
        .as_str()
        .unwrap()
        .rsplit_once("\n\nUser message:\n")
        .unwrap();
    assert!(history.contains("Provider context handoff."));
    assert!(history.contains(HISTORY_INPUT));
    assert!(history.contains(HISTORY_ANSWER));
    assert!(history.contains(SWITCH_INPUT));
    assert!(continuation.starts_with("Continue where you left off.\n\n"));
    assert!(continuation.contains(SWITCH_INPUT));
}
