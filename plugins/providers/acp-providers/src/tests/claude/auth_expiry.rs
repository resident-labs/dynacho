use super::*;

const EXPIRED: &str = "Failed to authenticate: OAuth session expired and could not be refreshed";

#[tokio::test]
async fn claude_oauth_expiry_is_reported_only_on_a_failed_result() {
    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;
    let log = Arc::new(FakeClaudeLog::default());
    log.outcomes.lock().unwrap().extend([
        vec![
            json!({"type":"assistant","message":{"content":[{"type":"text","text":EXPIRED}]}}),
            json!({"type":"result","subtype":"success","is_error":false,"result":EXPIRED}),
        ],
        vec![json!({"type":"result","is_error":true,"result":EXPIRED})],
    ]);
    let (state, _) = claude_test_state("claude-auth-expiry", log);

    let ordinary: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            claude_turn_input("ses_quote", "sonnet", "quote it"),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ordinary.answer, EXPIRED);
    assert_eq!(ordinary.error_code, None);

    let failed: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            claude_turn_input("ses_expired", "sonnet", "try it"),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        failed.error_code.as_deref(),
        Some("auth_expired"),
        "{failed:?}"
    );
    assert!(failed.error.as_deref().unwrap().contains(EXPIRED));
}
