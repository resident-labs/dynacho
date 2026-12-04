use nacho_contracts::tools::InvokeToolRes;
use tokio::time::{sleep, timeout};

use super::*;

const A_PROVIDER: &str = "claude-code";
const A_ACCOUNT: &str = "private-steer-a";
const A_MODEL: &str = "claude-sonnet-4-6";
const INITIAL: &str = "Answer the initial request with marker Cedar-23.";
const PRIVATE: &str = "Private steering marker Linden-67.";
const FIRST_ANSWER: &str = "Initial request answered.";
const STEER_ANSWER: &str = "Private instructions received.";

const CLAUDE: &str = r#"#!/bin/sh
set -eu
root=${0%/*}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$root/claude-wire.jsonl"
    case "$line" in
        *'"type":"control_request"'*)
            id=${line#*\"request_id\":\"}
            id=${id%%\"*}
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
            continue ;;
        *'"type":"user"'*Cedar-23*|*Cedar-23*'"type":"user"'*)
            : > "$root/first-prompt-held"
            remaining=300
            while [ ! -f "$root/release-first-prompt" ] && [ "$remaining" -gt 0 ]; do
                sleep 0.1
                remaining=$((remaining - 1))
            done
            [ -f "$root/release-first-prompt" ] || exit 2
            answer='Initial request answered.' ;;
        *'"type":"user"'*Linden-67*|*Linden-67*'"type":"user"'*)
            answer='Private instructions received.' ;;
        *) exit 3 ;;
    esac
    printf '{"type":"assistant","message":{"content":[{"type":"text","text":"%s"}]}}\n' "$answer"
    printf '{"type":"result","subtype":"success","result":"%s"}\n' "$answer"
done
"#;

#[tokio::test]
async fn private_steer_during_cli_prompt_is_logged_on_next_turn_and_handed_off_as_history() {
    let dir = tempfile::tempdir().unwrap();
    let host = boot_with_fake_clis(dir.path(), CLI, Some(CLAUDE)).await;
    let kernel = &host.kernel;
    let room = setup(&host).await;
    let room_id = room["room"]["id"].as_str().unwrap();
    let sid = room["root_session"]["id"].as_str().unwrap();
    let mut settled = subscribe_settlements(&host).await;

    post(kernel, room_id, INITIAL).await;
    wait_for_first_prompt(dir.path()).await;
    let running = binding(kernel, sid).await;
    assert!(running.in_flight);
    let a = running.owner.unwrap();
    assert_eq!(a.provider_id, A_PROVIDER);
    assert_eq!(a.account_id, A_ACCOUNT);
    let steered = call(
        kernel,
        ROOMS,
        "steer_session",
        json!({"room_id": room_id, "session_id": sid, "text": PRIVATE}),
    )
    .await;
    assert_eq!(steered, json!({"session_id": sid, "queued": true}));
    assert!(
        settled.try_recv().is_err(),
        "first prompt should still be held"
    );
    fs::write(dir.path().join("release-first-prompt"), "").unwrap();

    let first = next_settle(&mut settled).await;
    assert_completed(&first, sid, FIRST_ANSWER);
    let second = next_settle(&mut settled).await;
    assert_completed(&second, sid, STEER_ANSWER);
    assert_ne!(first["turn_id"], second["turn_id"]);
    assert_eq!(binding(kernel, sid).await.owner.as_ref(), Some(&a));
    assert_a_wire(dir.path());

    call(
        kernel,
        ROOMS,
        "owner_set_profile",
        json!({
            "room_id": room_id, "session_id": sid, "profile": "private-steer-b"
        }),
    )
    .await;
    post(kernel, room_id, NEXT_INPUT).await;
    let third = next_settle(&mut settled).await;
    assert_completed(&third, sid, HISTORY_ANSWER);
    assert_ne!(third["turn_id"], second["turn_id"]);
    let b = binding(kernel, sid).await.owner.unwrap();
    assert_eq!(b.provider_id, PROVIDER);
    assert_eq!(b.account_id, ACCOUNT);
    assert_ne!(b.native_session_id, a.native_session_id);
    assert_b_wire(dir.path(), &b.native_session_id);
    assert_private_history(kernel, sid).await;
    assert_no_feed_copy(kernel, room_id).await;
    assert!(settled.try_recv().is_err());
    host.shutdown().await;
}

async fn setup(host: &DynachoHost) -> Value {
    for (name, provider, account, model) in [
        ("private-steer-a", A_PROVIDER, A_ACCOUNT, A_MODEL),
        ("private-steer-b", PROVIDER, ACCOUNT, OLD_MODEL),
    ] {
        upsert_account(host, account, provider).await;
        call(
            &host.kernel,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {"name": name, "provider": provider, "model": model}
            }),
        )
        .await;
    }
    call(&host.kernel, ROOMS, "create_room", json!({
        "name": "Private steering history", "root_profile": "private-steer-a", "root_host": "local"
    })).await
}

async fn wait_for_first_prompt(dir: &Path) {
    let held = dir.join("first-prompt-held");
    timeout(Duration::from_secs(15), async {
        while !held.is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mock Claude did not hold the first prompt");
}

fn assert_completed(event: &Value, sid: &str, answer: &str) {
    assert_eq!(event["session_id"], sid);
    assert_eq!(event["outcome"], "completed", "{event}");
    assert_eq!(event["final_text"], answer, "{event}");
}

async fn binding(kernel: &Kernel, sid: &str) -> SessionBindingRes {
    serde_json::from_value(
        call(
            kernel,
            dyna_acp_providers::SERVICE,
            SESSION_BINDING,
            json!({
                "session_id": sid
            }),
        )
        .await,
    )
    .unwrap()
}

fn assert_a_wire(dir: &Path) {
    let mut inputs = Vec::new();
    for line in fs::read_to_string(dir.join("claude-wire.jsonl"))
        .unwrap()
        .lines()
    {
        let frame: Value = serde_json::from_str(line).unwrap();
        if frame["type"] == "user" {
            inputs.push(frame["message"]["content"].as_str().unwrap().to_owned());
        }
    }
    let [first, second] = inputs.as_slice() else {
        panic!("expected two prompts on A: {inputs:?}");
    };
    assert!(first.contains(INITIAL), "{first}");
    assert!(!first.contains(PRIVATE), "{first}");
    assert_eq!(second.matches(PRIVATE).count(), 1, "{second}");
    assert!(second.ends_with(PRIVATE), "{second}");
}

fn assert_b_wire(dir: &Path, native_session_id: &str) {
    let frames = wire_requests(dir);
    let prompts: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect();
    let [prompt] = prompts.as_slice() else {
        panic!("expected one prompt on B: {frames:?}");
    };
    assert_eq!(prompt["params"]["sessionId"], native_session_id);
    assert!(frames.iter().any(|frame| frame["method"] == "session/new"));
    assert!(
        frames
            .iter()
            .all(|frame| frame["method"] != "session/resume")
    );
    let (history, current) = handoff_parts(prompt);
    assert_eq!(history.matches(PRIVATE).count(), 1, "{history}");
    assert!(!history.contains(NEXT_INPUT), "{history}");
    assert!(!current.contains(PRIVATE), "{current}");
    assert_eq!(current.split_once("\n\n").unwrap().1, NEXT_INPUT);
}

async fn assert_private_history(kernel: &Kernel, sid: &str) {
    let page = read_history(
        kernel,
        sid,
        json!({"action": "list", "after_seq": 0, "seq": null, "offset": null}),
    )
    .await;
    assert_eq!(
        page["next_after_seq"],
        Value::Null,
        "fixture should fit on one page"
    );
    let mut user_inputs = Vec::new();
    for entry in page["items"].as_array().unwrap() {
        if entry["kind"] == "user_message" {
            let item = read_history(
                kernel,
                sid,
                json!({"action": "read", "after_seq": null, "seq": entry["seq"], "offset": null}),
            )
            .await;
            user_inputs.push(item["text"].as_str().unwrap().to_owned());
        }
    }
    let [first, private, current] = user_inputs.as_slice() else {
        panic!("expected three logged user turns: {user_inputs:?}");
    };
    assert!(
        first.contains(INITIAL) && !first.contains(PRIVATE),
        "{first}"
    );
    assert_eq!(private, PRIVATE);
    assert!(
        current.contains(NEXT_INPUT) && !current.contains(PRIVATE),
        "{current}"
    );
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

async fn assert_no_feed_copy(kernel: &Kernel, room_id: &str) {
    let feed = call(kernel, ROOMS, "read_feed", json!({"room_id": room_id})).await;
    let feed = feed.to_string();
    assert!(
        feed.contains(INITIAL) && feed.contains(NEXT_INPUT),
        "{feed}"
    );
    assert!(
        !feed.contains(PRIVATE),
        "private steering leaked into feed: {feed}"
    );
}
