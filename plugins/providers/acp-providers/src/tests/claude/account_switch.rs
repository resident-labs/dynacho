use dyna_accounts_contracts::RESET_ACCOUNT_CONVERSATION;

use super::*;
use crate::host::kv_put;
use crate::manifest::NS;
use crate::supervisor::{acp_sid_key, persisted_acp_session};

const SESSION: &str = "ses_switch";

async fn turn_for(
    state: &AgentCliState,
    host: &FakeHost,
    account: &str,
    prompt: &str,
) -> Result<Value, HostError> {
    let mut input = claude_turn_input(SESSION, "sonnet", prompt);
    input["model_config"]["account_id"] = json!(account);
    api::dispatch(state, host, "run_external_turn", input).await
}

async fn reset(state: &AgentCliState, host: &FakeHost, account: &str) -> Result<Value, HostError> {
    api::dispatch(
        state,
        host,
        RESET_ACCOUNT_CONVERSATION,
        json!({"session_id": SESSION, "provider_id": "claude-code", "account_id": account}),
    )
    .await
}

#[tokio::test]
async fn scoped_reset_failure_keeps_the_outgoing_conversation() {
    let host = FakeHost::new();
    let log = Arc::new(FakeClaudeLog::default());
    let (state, _) = claude_test_state("claude-reset-failure", Arc::clone(&log));
    turn_for(&state, &host, "a", "original work").await.unwrap();
    let old = persisted_acp_session(&host, SESSION).await.unwrap();
    assert_eq!(
        reset(&state, &host, "b").await.unwrap_err().code,
        "conversation_owner_mismatch"
    );
    *host.fail_affinity_clear.lock().unwrap() = true;
    assert_eq!(
        reset(&state, &host, "a").await.unwrap_err().code,
        "storage_error"
    );
    assert_eq!(log.spawn_args.lock().unwrap().len(), 1);
    assert_eq!(persisted_acp_session(&host, SESSION).await.unwrap(), old);
}

#[tokio::test]
async fn scoped_reset_preserves_the_workspace_and_next_claude_launch_is_fresh() {
    let host = FakeHost::new();
    host.thread_sandboxes
        .lock()
        .unwrap()
        .insert(SESSION.to_owned(), "fake-sandbox".to_owned());
    let log = Arc::new(FakeClaudeLog::default());
    let (state, dir) = claude_test_state("claude-switch", Arc::clone(&log));
    turn_for(&state, &host, "a", "original work").await.unwrap();
    let old = persisted_acp_session(&host, SESSION)
        .await
        .unwrap()
        .unwrap();
    let marker = dir
        .join("sessions")
        .join(SESSION)
        .join("cwd")
        .join("work.txt");
    fs::write(&marker, "work").unwrap();
    let credentials = state
        .account_dir("claude-code", "a")
        .join("credential-marker");
    fs::write(&credentials, "unchanged").unwrap();
    let events = host.session_events.lock().unwrap().clone();

    reset(&state, &host, "a").await.unwrap();
    reset(&state, &host, "a").await.unwrap();
    assert!(state.supervisor.get(SESSION).is_none());
    assert!(
        persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "work");
    assert_eq!(fs::read_to_string(&credentials).unwrap(), "unchanged");
    assert_eq!(*host.session_events.lock().unwrap(), events);
    assert!(host.calls_to(FAKE_SANDBOX_SERVICE, "clear").is_empty());
    assert_eq!(
        host.calls_to(ACCOUNTS_SERVICE, CLEAR_SESSION_AFFINITY),
        vec![json!({"session_id": SESSION, "provider_id": "claude-code"}); 2]
    );

    turn_for(
        &state,
        &host,
        "b",
        "Read .dyna/transcripts/t1.md and continue.",
    )
    .await
    .unwrap();
    let new = persisted_acp_session(&host, SESSION)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(new.provider_id.as_deref(), Some("claude-code"));
    assert_eq!(new.account_id, "b");
    assert_ne!(new.acp_session_id, old.acp_session_id);
    let spawns = log.spawn_args.lock().unwrap();
    assert_eq!(spawns.len(), 2);
    assert!(spawns[1].iter().any(|arg| arg == "--session-id"));
    assert!(!spawns[1].iter().any(|arg| arg == "--resume"));
    assert_eq!(
        log.user_messages.lock().unwrap()[1]["message"]["content"],
        "Read .dyna/transcripts/t1.md and continue."
    );
}

#[tokio::test]
async fn selected_claude_account_starts_fresh_without_a_switch_marker_warm_or_cold() {
    for warm in [true, false] {
        let host = FakeHost::new();
        let log = Arc::new(FakeClaudeLog::default());
        let (state, _dir) = claude_test_state("claude-selected-account", Arc::clone(&log));
        turn_for(&state, &host, "a", "old prompt").await.unwrap();
        let old = persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .unwrap();
        if !warm {
            assert_eq!(state.supervisor.reap_idle(Duration::ZERO).await, [SESSION]);
        }

        turn_for(&state, &host, "b", "next prompt").await.unwrap();

        let new = persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new.account_id, "b");
        assert_ne!(new.acp_session_id, old.acp_session_id);
        let spawns = log.spawn_args.lock().unwrap();
        assert_eq!(spawns.len(), 2);
        assert!(spawns[1].iter().any(|arg| arg == "--session-id"));
        assert!(!spawns[1].iter().any(|arg| arg == "--resume"));
        assert!(
            host.calls_to(ACCOUNTS_SERVICE, CLEAR_SESSION_AFFINITY)
                .is_empty()
        );
    }
}

#[tokio::test]
async fn failed_replacement_handle_read_keeps_the_warm_clients_mcp_authorization() {
    use crate::{mcp, tests::mcp_and_accounts::post_mcp};

    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeClaudeLog::default());
    let (state, dir) = claude_test_state("claude-warm-mcp-auth", Arc::clone(&log));
    let server = mcp::spawn_server(
        "127.0.0.1:0",
        Arc::clone(&host),
        Arc::clone(&state.mcp_registry),
    )
    .await
    .unwrap();
    state.set_mcp_addr(server.addr);
    turn_for(&state, &host, "a", "old prompt").await.unwrap();
    let path = dir.join("sessions").join(SESSION).join(MCP_CONFIG_FILE);
    let config: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let sandbox = &config["mcpServers"]["sandbox"];
    let url = sandbox["url"].as_str().unwrap();
    let bearer = sandbox["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();

    *host.fail_kv_get.lock().unwrap() = Some(acp_sid_key(SESSION));
    assert_eq!(
        turn_for(&state, &host, "b", "replacement")
            .await
            .unwrap_err()
            .code,
        "storage_error"
    );
    assert_eq!(log.spawn_args.lock().unwrap().len(), 1);
    assert_eq!(state.supervisor.get(SESSION).unwrap().account_id, "a");
    let (status, _) = post_mcp(url, bearer, json!({"jsonrpc":"2.0","id":1,"method":"ping"})).await;
    assert_eq!(status, 200);
}

async fn seed_legacy_handle(host: &FakeHost, account: &str) {
    kv_put(
        host,
        NS,
        &acp_sid_key(SESSION),
        &json!({"account_id":account, "acp_session_id":"legacy"}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn cold_legacy_owner_lookup_errors_propagate_but_an_unknown_owner_starts_fresh() {
    let host = FakeHost::new();
    let log = Arc::new(FakeClaudeLog::default());
    let (state, _dir) = claude_test_state("claude-unknown-owner", Arc::clone(&log));
    seed_legacy_handle(&host, "deleted").await;

    *host.fail_accounts_list.lock().unwrap() = true;
    assert_eq!(
        turn_for(&state, &host, "deleted", "next prompt")
            .await
            .unwrap_err()
            .code,
        "storage_error"
    );
    assert!(log.spawn_args.lock().unwrap().is_empty());
    *host.fail_accounts_list.lock().unwrap() = false;

    turn_for(&state, &host, "deleted", "next prompt")
        .await
        .unwrap();

    let handle = persisted_acp_session(&host, SESSION)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(handle.provider_id.as_deref(), Some("claude-code"));
    assert_ne!(handle.acp_session_id, "legacy");
    let spawns = log.spawn_args.lock().unwrap();
    assert_eq!(spawns.len(), 1);
    assert!(spawns[0].iter().any(|arg| arg == "--session-id"));
    assert!(!spawns[0].iter().any(|arg| arg == "--resume"));
}

#[tokio::test]
async fn cold_legacy_handle_requires_independent_evidence_of_ownership() {
    let host = FakeHost::new();
    let log = Arc::new(FakeClaudeLog::default());
    let (state, _dir) = claude_test_state("claude-legacy-owner", Arc::clone(&log));
    seed_legacy_handle(&host, "a").await;

    assert_eq!(
        reset(&state, &host, "a").await.unwrap_err().code,
        "conversation_owner_unknown"
    );
    assert!(
        persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .is_some()
    );
    seed_account(&host, "a", "other-provider", false).await;
    assert_eq!(
        reset(&state, &host, "a").await.unwrap_err().code,
        "conversation_owner_mismatch"
    );
    assert!(log.spawn_args.lock().unwrap().is_empty());
    assert!(
        host.calls_to(ACCOUNTS_SERVICE, CLEAR_SESSION_AFFINITY)
            .is_empty()
    );

    seed_legacy_handle(&host, "default").await;
    seed_account(&host, "default", "claude-code", false).await;
    assert_eq!(
        reset(&state, &host, "default").await.unwrap_err().code,
        "conversation_owner_unknown"
    );
    seed_legacy_handle(&host, "a").await;
    seed_account(&host, "a", "claude-code", true).await;
    reset(&state, &host, "a").await.unwrap();
    assert!(
        persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .is_none()
    );
}
