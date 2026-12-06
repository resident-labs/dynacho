#![allow(clippy::unwrap_used)]

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, REGISTER_PROVIDER};
use dynacho_host::{DynachoHost, PluginsConfig};
use nacho_contracts::agent::LoopPhase;
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use nacho_kernel::Payload;
use serde_json::{Value, json};

const ROOMS: &str = "service.dyna_rooms";

async fn call(host: &DynachoHost, service: &str, method: &str, args: Value) -> Payload {
    host.owner
        .call_service(service, method, Payload::json(&args).unwrap())
        .await
        .unwrap()
}

async fn room(host: &DynachoHost, id: &str) -> String {
    let created: Value = call(
        host,
        ROOMS,
        "create_room",
        json!({"id":id,"name":id,"root_profile":"mock"}),
    )
    .await
    .parse_json()
    .unwrap();
    created["root_session"]["id"].as_str().unwrap().to_owned()
}

async fn skill(host: &DynachoHost, session: &str, args: Value) -> InvokeToolRes {
    call(
        host,
        services::TOOLS,
        "invoke",
        json!({"session_id":session,"tool_name":"skill","arguments":args}),
    )
    .await
    .parse_json()
    .unwrap()
}

async fn model_step(host: &DynachoHost, session: &str) -> Vec<ChatMessage> {
    let turn: nacho_contracts::agent::TurnRes = call(
        host,
        services::LOOP,
        "run_turn",
        json!({
            "session_id": session, "prompt": "Check available procedures", "step_budget": 1,
            "model_config": {"provider": dyna_profiles::SERVICE, "model": "mock"}
        }),
    )
    .await
    .parse_json()
    .unwrap();
    assert!(
        matches!(
            turn.phase,
            LoopPhase::Completed { .. } | LoopPhase::PendingExec { .. }
        ),
        "{:?}",
        turn.phase
    );
    let res: nacho_contracts::session::CheckpointGetRes = call(
        host,
        services::SESSION,
        "get_checkpoint",
        json!({"session_id":session}),
    )
    .await
    .parse_json()
    .unwrap();
    let checkpoint: nacho_contracts::agent::LoopCheckpoint =
        serde_json::from_value(res.checkpoint.unwrap()).unwrap();
    checkpoint.messages
}

async fn room_with_mock_child() -> (DynachoHost, String, String) {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    call(
        &host,
        ACCOUNTS_SERVICE,
        REGISTER_PROVIDER,
        json!({"plugin_id":"test.mock", "provider": {
            "id":"mock", "name":"Mock", "icon":"", "service":services::LLM
        }}),
    )
    .await;
    call(
        &host,
        dyna_profiles::SERVICE,
        "create",
        json!({"profile":{"name":"mock", "provider":"mock", "model":"mock", "codemode_only": false}}),
    )
    .await;
    let root = room(&host, "home").await;
    let started: Value = call(
        &host,
        ROOMS,
        "owner_start_session",
        json!({"room_id":"home","name":"worker","parent":root,"profile":"mock"}),
    )
    .await
    .parse_json()
    .unwrap();
    let child = started["session"]["id"].as_str().unwrap().to_owned();
    (host, root, child)
}

#[tokio::test]
async fn room_skills_reach_the_model_as_headers_then_updates() {
    let (host, root, child) = room_with_mock_child().await;
    let other = room(&host, "away").await;
    let initial = model_step(&host, &child).await;
    let prompt = &initial
        .iter()
        .find(|msg| msg.role == "system")
        .unwrap()
        .content;
    for name in ["session-briefing", "pull-requests", "stuck-session"] {
        let read = skill(&host, &child, json!({"action":"read","name":name})).await;
        assert!(read.ok, "{}", read.output);
        let pack: Value = serde_json::from_str(&read.output).unwrap();
        let text = pack["text"].as_str().unwrap();
        let heading = text.lines().find(|line| line.starts_with("## ")).unwrap();
        assert!(prompt.contains(&format!("\n{name}: ")));
        assert!(!prompt.contains(heading), "leaked {heading}");
    }

    let doc =
        "---\nname: room-check\ndescription: Verify local settings\n---\nCopy the room identifier.";
    let saved = skill(
        &host,
        &root,
        json!({"action":"save","name":"room-check","skill_md":doc}),
    )
    .await;
    assert!(saved.ok, "{}", saved.output);
    let added = model_step(&host, &child).await;
    assert!(added[initial.len()..].iter().any(|msg| {
        msg.content
            .lines()
            .any(|line| line == "+room-check: Verify local settings")
    }));
    assert!(
        !added
            .iter()
            .any(|msg| msg.content.contains("Copy the room identifier."))
    );
    assert!(
        !model_step(&host, &other)
            .await
            .iter()
            .any(|msg| msg.content.contains("room-check"))
    );
    assert!(
        !skill(&host, &other, json!({"action":"read","name":"room-check"}))
            .await
            .ok
    );

    let removed = skill(&host, &root, json!({"action":"remove","name":"room-check"})).await;
    assert!(removed.ok, "{}", removed.output);
    let after = model_step(&host, &child).await;
    assert!(after[added.len()..].iter().any(|msg| {
        msg.content
            .lines()
            .any(|line| line == "-room-check: Verify local settings")
    }));
    host.shutdown().await;
}
