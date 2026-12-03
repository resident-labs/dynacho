use nacho_contracts::agent::ExternalTurnRes;

use super::*;

#[test]
fn explicit_rpc_403_code_is_a_restriction_even_without_message_markers() {
    assert!(matches!(
        classify_text("acp_403: request blocked", 0),
        TurnErrorKind::Restricted { .. }
    ));
}

#[tokio::test]
async fn current_acp_restriction_takes_precedence_over_a_stale_quota_step() {
    let restricted = run_acp_error("HTTP 403: request blocked", "Error 429: QUOTA_EXHAUSTED").await;
    assert!(restricted.answer.is_empty());
    assert_eq!(restricted.error_code.as_deref(), Some("account_restricted"));
    assert!(restricted.error.unwrap().contains("HTTP 403"));
}

#[tokio::test]
async fn saved_restriction_still_takes_precedence_over_a_generic_internal_error() {
    let restricted = run_acp_error("INTERNAL", "VALIDATION_REQUIRED").await;
    assert_eq!(restricted.error_code.as_deref(), Some("account_restricted"));
    assert_eq!(restricted.error.as_deref(), Some("VALIDATION_REQUIRED"));
}

#[tokio::test]
async fn saved_quota_error_still_provides_the_reset_hint() {
    let quota = run_acp_error("HTTP 429", "Error 429: QUOTA_EXHAUSTED Resets in 4m42s").await;
    assert_eq!(quota.error_code.as_deref(), Some("rate_limited"));
    assert!(quota.error.unwrap().contains("Resets in 4m42s"));
}

async fn run_acp_error(current: &str, saved: &str) -> ExternalTurnRes {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err(current.to_owned()));
    let vendor = Arc::new(AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook"));
    let state = test_state("agy-restriction", vec![vendor], Arc::clone(&log));
    let account = state.account_dir("antigravity", "default");
    write_error_db(&account, "acp_1", 17, saved);
    let req = json!({
        "session_id": "ses_agy_restriction",
        "turn_id": 1,
        "model_config": { "provider": "antigravity", "model": "fake-model" },
        "prompt": "hello",
    });
    let res = api::dispatch(&state, &host, "run_external_turn", req)
        .await
        .unwrap();
    assert_eq!(log.params_for("session/prompt").len(), 1);
    decode(res).unwrap()
}
