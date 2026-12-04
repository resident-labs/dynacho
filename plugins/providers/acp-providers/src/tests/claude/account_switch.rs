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
async fn switching_claude_accounts_requires_a_scoped_reset_and_starts_fresh() {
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

    assert_eq!(
        turn_for(&state, &host, "b", "too soon")
            .await
            .unwrap_err()
            .code,
        "conversation_owner_mismatch"
    );
    assert_eq!(
        reset(&state, &host, "b").await.unwrap_err().code,
        "conversation_owner_mismatch"
    );
    *host.fail_affinity_clear.lock().unwrap() = true;
    assert_eq!(
        reset(&state, &host, "a").await.unwrap_err().code,
        "storage_error"
    );
    assert_eq!(
        turn_for(&state, &host, "b", "still too soon")
            .await
            .unwrap_err()
            .code,
        "conversation_owner_mismatch"
    );
    assert_eq!(log.spawn_args.lock().unwrap().len(), 1);
    assert_eq!(
        persisted_acp_session(&host, SESSION).await.unwrap(),
        Some(old.clone())
    );

    *host.fail_affinity_clear.lock().unwrap() = false;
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
        vec![json!({"session_id": SESSION, "provider_id": "claude-code"}); 3]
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
async fn cold_legacy_handle_requires_independent_evidence_of_ownership() {
    let host = FakeHost::new();
    let log = Arc::new(FakeClaudeLog::default());
    let (state, _dir) = claude_test_state("claude-legacy-owner", Arc::clone(&log));
    let key = acp_sid_key(SESSION);
    kv_put(
        &host,
        NS,
        &key,
        &json!({"account_id":"a", "acp_session_id":"legacy"}),
    )
    .await
    .unwrap();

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

    kv_put(
        &host,
        NS,
        &key,
        &json!({"account_id":"default", "acp_session_id":"legacy"}),
    )
    .await
    .unwrap();
    seed_account(&host, "default", "claude-code", false).await;
    assert_eq!(
        reset(&state, &host, "default").await.unwrap_err().code,
        "conversation_owner_unknown"
    );
    kv_put(
        &host,
        NS,
        &key,
        &json!({"account_id":"a", "acp_session_id":"legacy"}),
    )
    .await
    .unwrap();
    seed_account(&host, "a", "claude-code", true).await;
    reset(&state, &host, "a").await.unwrap();
    assert!(
        persisted_acp_session(&host, SESSION)
            .await
            .unwrap()
            .is_none()
    );
}
