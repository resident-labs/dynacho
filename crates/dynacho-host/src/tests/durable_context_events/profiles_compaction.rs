use std::time::Duration;

use dyna_accounts_contracts::{ACCOUNTS_SERVICE, REGISTER_PROVIDER, UPSERT_ACCOUNT};
use nacho_contracts::agent::{CompactRes, LoopCheckpoint};
use nacho_contracts::services;
use nacho_contracts::session::CheckpointGetRes;
use nacho_contracts::storage::KvGetRes;
use nacho_kernel::{Kernel, Payload, PluginInstance};

use super::{
    ACTIVITY_SENTINEL, Arc, GetEventsRes, LoopPhase, MockPromptProvider, PROVIDER, TurnRes, Value,
    append_activity_sentinel, call, json,
};
use crate::boot::DynachoHost;
use crate::config::PluginsConfig;

const ACCOUNT: &str = "mock-compact-account";

async fn room_session(
    kernel: &Kernel,
    mock: Arc<MockPromptProvider>,
    context_budget: Option<u32>,
) -> (String, String) {
    let plugin_id = mock.describe().id;
    kernel
        .register_plugin(mock, Payload::empty())
        .await
        .unwrap();
    kernel
        .call_service(
            ACCOUNTS_SERVICE,
            REGISTER_PROVIDER,
            Payload::json(&json!({
                "plugin_id": plugin_id,
                "provider": {"id": "mock", "name": "Mock", "icon": "", "service": PROVIDER}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    kernel
        .call_service(
            ACCOUNTS_SERVICE,
            UPSERT_ACCOUNT,
            Payload::json(&json!({
                "id": ACCOUNT, "provider_id": "mock", "label": "Mock account",
                "identity": "mock@local.test", "state": "active"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let _: Value = call(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({"profile": {"name": "mock", "provider": "mock", "model": "mock", "context_budget": context_budget, "codemode_only": false}}),
    )
    .await;
    let room: Value = call(
        kernel,
        "service.dyna_rooms",
        "create_room",
        json!({"name": "profile-compaction", "root_profile": "mock"}),
    )
    .await;
    (
        room["room"]["id"].as_str().unwrap().to_owned(),
        room["root_session"]["id"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn compact_routes_the_background_summary_through_the_room_profile() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let kernel = &host.kernel;
    let mock = Arc::new(MockPromptProvider::default());
    let (_, sid) = room_session(kernel, Arc::clone(&mock), None).await;
    let long_turn = "oversized earlier turn ".repeat(3_200);
    for prompt in ["early turn", &long_turn, "recent turn"] {
        let turn: TurnRes = call(
            kernel,
            services::LOOP,
            "run_turn",
            json!({
                "session_id": sid, "prompt": prompt,
                "model_config": {"provider": dyna_profiles::SERVICE, "model": "mock"}
            }),
        )
        .await;
        assert!(
            matches!(turn.phase, LoopPhase::Completed { .. }),
            "{turn:?}"
        );
    }
    let compact: CompactRes = call(
        kernel,
        services::LOOP,
        "compact",
        json!({"session_id": sid}),
    )
    .await;
    assert!(compact.compacted);
    assert!(compact.messages_after < compact.messages_before);
    assert_summary_call(&mock, &sid, &long_turn);
    assert_compacted_history(kernel, &sid, &long_turn).await;
    host.shutdown().await;
}

#[tokio::test]
async fn room_profile_budget_automatically_compacts_before_the_next_model_step() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let kernel = &host.kernel;
    let mock = Arc::new(MockPromptProvider::default());
    let (room, sid) = room_session(kernel, Arc::clone(&mock), Some(60_000)).await;

    let older = "older-context ".repeat(7_500);
    let newest = "newest-input ".repeat(8_000);
    post_and_wait(kernel, &room, "first short turn", 1).await;
    append_activity_sentinel(kernel, &sid).await;
    post_and_wait(kernel, &room, &older, 2).await;
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "no summary below the threshold");
        assert!(
            requests
                .iter()
                .all(|req| req.stream_session_id.as_deref() == Some(sid.as_str()))
        );
    }

    post_and_wait(kernel, &room, &newest, 3).await;
    assert_automatic_summary(&mock, &sid, &older, &newest);
    let events: GetEventsRes = call(
        kernel,
        services::SESSION,
        "get_events",
        json!({"session_id": sid}),
    )
    .await;
    assert_eq!(
        events
            .events
            .iter()
            .filter(|event| event.kind == "compacted")
            .count(),
        1
    );
    host.shutdown().await;
}

fn assert_automatic_summary(mock: &MockPromptProvider, sid: &str, older: &str, newest: &str) {
    let requests = mock.requests.lock().unwrap();
    let [_, before, summary, after] = requests.as_slice() else {
        panic!("expected three room turns and exactly one summary");
    };
    for request in [before, summary, after] {
        assert!(
            !serde_json::to_string(request)
                .unwrap()
                .contains(ACTIVITY_SENTINEL)
        );
    }
    assert_eq!(summary.stream_session_id, None);
    assert_eq!(summary.config.account_id.as_deref(), Some(ACCOUNT));
    assert_eq!(summary.config.max_tokens, Some(4096));
    assert!(summary.messages[1].content.contains(older));
    assert_eq!(after.stream_session_id.as_deref(), Some(sid));
    assert!(
        after
            .messages
            .iter()
            .any(|msg| msg.content.starts_with("[Conversation compacted"))
    );
    assert!(
        after
            .messages
            .iter()
            .all(|msg| !msg.content.contains(older))
    );
    assert!(
        after
            .messages
            .iter()
            .any(|msg| msg.role == "user" && msg.content.contains(newest))
    );
    let before_bytes: usize = before.messages.iter().map(|msg| msg.content.len()).sum();
    let after_bytes: usize = after.messages.iter().map(|msg| msg.content.len()).sum();
    assert!(after_bytes < before_bytes + newest.len());
}

async fn post_and_wait(kernel: &Kernel, room: &str, text: &str, answers: usize) {
    let _: Value = call(
        kernel,
        "service.dyna_rooms",
        "owner_post",
        json!({"room_id": room, "text": text}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let feed: Vec<Value> = call(
                kernel,
                "service.dyna_rooms",
                "read_feed",
                json!({"room_id": room}),
            )
            .await;
            if feed
                .iter()
                .filter(|entry| entry["post"]["text"] == "mock answer")
                .count()
                >= answers
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("room turn did not settle");
}

fn assert_summary_call(mock: &MockPromptProvider, sid: &str, long_turn: &str) {
    let requests = mock.requests.lock().unwrap();
    let [first, _, _, summary] = requests.as_slice() else {
        panic!("expected three turns and one summary");
    };
    assert_eq!(first.stream_session_id.as_deref(), Some(sid));
    assert_eq!(first.config.account_id.as_deref(), Some(ACCOUNT));
    assert_eq!(summary.config.provider, "mock");
    assert_eq!(summary.config.model, "mock");
    assert_eq!(summary.config.account_id.as_deref(), Some(ACCOUNT));
    assert_eq!(summary.config.max_tokens, Some(4096));
    assert_eq!(summary.stream_session_id, None);
    assert!(summary.messages[1].content.contains(long_turn));
}

async fn assert_compacted_history(kernel: &Kernel, sid: &str, long_turn: &str) {
    let saved: CheckpointGetRes = call(
        kernel,
        services::SESSION,
        "get_checkpoint",
        json!({"session_id": sid}),
    )
    .await;
    let checkpoint: LoopCheckpoint = serde_json::from_value(saved.checkpoint.unwrap()).unwrap();
    assert!(
        checkpoint
            .messages
            .iter()
            .any(|msg| msg.content.starts_with("[Conversation compacted"))
    );
    assert!(
        checkpoint
            .messages
            .iter()
            .all(|msg| !msg.content.contains(long_turn))
    );
    let stream: KvGetRes = call(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({"namespace": "loop_stream", "key": sid}),
    )
    .await;
    assert!(stream.value.is_none());
    let events: GetEventsRes = call(
        kernel,
        services::SESSION,
        "get_events",
        json!({"session_id": sid}),
    )
    .await;
    assert_eq!(
        events
            .events
            .iter()
            .filter(|event| event.kind == "assistant_message")
            .count(),
        3
    );
    assert!(events.events.iter().any(|event| event.kind == "compacted"));
}
