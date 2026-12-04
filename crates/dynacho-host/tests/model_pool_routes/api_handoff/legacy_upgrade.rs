use nacho_contracts::agent::ClearRes;
use nacho_contracts::tools::InvokeToolRes;

use super::*;

const BEFORE_CLEAR: &str = "Legacy input before /clear has marker Quarry-63.";
const AFTER_CLEAR: &str = "Legacy input after /clear has marker Lantern-84.";
const FIRST_MANAGED: &str = "First Rooms-managed input has marker Alder-57.";
const AFTER_SWITCH: &str = "New request for the other account has marker Flint-92.";
const HANDOFF: &str = "Provider context handoff.";

#[tokio::test]
async fn legacy_clear_keeps_prior_inputs_out_of_automatic_handoff_after_upgrade() {
    let (mut fixture, source) = SwitchingRoom::unstarted().await;
    let old_seq = prepare_legacy_conversation(&mut fixture, &source).await;

    let first = fixture.send(FIRST_MANAGED).await;
    assert_eq!(first["outcome"], "completed", "{first}");
    assert_eq!(first["final_text"], ANSWER);
    let wire_a = fixture.upstream.requests.try_recv().unwrap();
    assert_pinned_route(&wire_a, &fixture.sid, &source);
    let users = user_messages(&wire_a);
    assert!(users.contains(&AFTER_CLEAR), "{users:?}");
    assert!(
        users.iter().any(|text| text.ends_with(FIRST_MANAGED)),
        "{users:?}"
    );
    assert_excludes(&wire_a, &[BEFORE_CLEAR, HANDOFF]);
    assert_eq!(
        fixture
            .checkpoint()
            .await
            .model_config
            .account_id
            .as_deref(),
        Some(source.id.as_str())
    );

    fixture.retire_source(&source.id, false).await;
    let switched = fixture.send(AFTER_SWITCH).await;
    assert_eq!(switched["outcome"], "completed", "{switched}");
    assert_eq!(switched["final_text"], ANSWER);
    assert_ne!(first["turn_id"], switched["turn_id"]);
    let wire_b = fixture.upstream.requests.try_recv().unwrap();
    assert_switch_wire(&wire_b, &source);
    assert_manual_history(&fixture, old_seq).await;
    assert!(fixture.upstream.requests.try_recv().is_err());
    assert!(fixture.settled.try_recv().is_err());
    fixture.upstream.shutdown().await;
}

async fn prepare_legacy_conversation(fixture: &mut SwitchingRoom, source: &Pin) -> u64 {
    legacy_turn(fixture, source, BEFORE_CLEAR).await;
    let cleared: ClearRes = call(
        &fixture.upstream.host.kernel,
        services::LOOP,
        "clear",
        json!({"session_id": fixture.sid}),
    )
    .await;
    assert!(cleared.cleared);
    assert!(fixture.checkpoint().await.messages.is_empty());
    legacy_turn(fixture, source, AFTER_CLEAR).await;
    let checkpoint = fixture.checkpoint().await;
    assert_eq!(
        checkpoint.model_config.account_id.as_deref(),
        Some(source.id.as_str())
    );
    assert!(
        checkpoint
            .messages
            .iter()
            .any(|message| message.role == "user" && message.content == AFTER_CLEAR)
    );
    assert!(
        checkpoint
            .messages
            .iter()
            .all(|message| !message.content.contains(BEFORE_CLEAR))
    );
    assert!(
        fixture
            .kv(format!("last_binding/{}", fixture.sid))
            .await
            .is_none()
    );
    assert!(fixture.settled.try_recv().is_err());
    fixture
        .events()
        .await
        .into_iter()
        .find_map(|event| {
            (event.kind == "user_message" && event.payload["content"] == BEFORE_CLEAR)
                .then_some(event.seq)
        })
        .expect("legacy /clear should leave the older input in the session log")
}

async fn legacy_turn(fixture: &mut SwitchingRoom, source: &Pin, text: &str) {
    let run = call::<TurnRes>(
        &fixture.upstream.host.kernel,
        services::LOOP,
        "run_turn",
        json!({
            "session_id": fixture.sid, "prompt": text,
            "model_config": {"provider": dyna_profiles::SERVICE, "model": PROFILE, "account_id": source.id}
        }),
    );
    let result = timeout(LIMIT, run).await.unwrap();
    assert_eq!(
        result.phase,
        LoopPhase::Completed {
            answer: ANSWER.to_owned()
        }
    );
    let wire = fixture.upstream.requests.try_recv().unwrap();
    assert_pinned_route(&wire, &fixture.sid, source);
    assert!(user_messages(&wire).contains(&text));
    if text == AFTER_CLEAR {
        assert_excludes(&wire, &[BEFORE_CLEAR]);
    }
}

fn assert_switch_wire(wire: &Received, source: &Pin) {
    let other_key = KEYS.into_iter().find(|key| *key != source.key).unwrap();
    assert_eq!(
        wire.headers[header::AUTHORIZATION].to_str().unwrap(),
        format!("Bearer {other_key}")
    );
    assert_excludes(wire, &[BEFORE_CLEAR, AFTER_CLEAR]);
    let users = user_messages(wire);
    let [inline] = users.as_slice() else {
        panic!("expected only the new input with its inline history: {users:?}");
    };
    let (history, current) = inline.rsplit_once("\n\nUser message:\n").unwrap();
    assert!(history.starts_with(HANDOFF), "{history}");
    assert_eq!(history.matches(FIRST_MANAGED).count(), 1, "{history}");
    assert!(!history.contains(AFTER_SWITCH), "{history}");
    assert!(!current.contains(FIRST_MANAGED), "{current}");
    assert!(current.ends_with(AFTER_SWITCH), "{current}");
}

fn user_messages(wire: &Received) -> Vec<&str> {
    wire.req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap())
        .collect()
}

fn assert_excludes(wire: &Received, needles: &[&str]) {
    let body = wire.req.to_string();
    for &text in needles {
        assert!(!body.contains(text), "unexpected {text:?} in {body}");
    }
}

async fn assert_manual_history(fixture: &SwitchingRoom, seq: u64) {
    let result: InvokeToolRes = call(
        &fixture.upstream.host.kernel,
        ROOMS,
        "invoke_tool",
        json!({
            "session_id": fixture.sid, "tool_name": "history",
            "arguments": {"action": "read", "seq": seq}
        }),
    )
    .await;
    assert!(result.ok, "{result:?}");
    let item: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(item["kind"], "user_message");
    assert_eq!(item["text"], BEFORE_CLEAR);
}
