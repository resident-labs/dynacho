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
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes.lock().unwrap().extend([
        Err("HTTP 403: request blocked".to_owned()),
        Err("Prompt failed".to_owned()),
    ]);
    let vendor = Arc::new(AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook"));
    let state = test_state("agy-restriction", vec![vendor], Arc::clone(&log));
    let account = state.account_dir("antigravity", "default");
    write_error_db(&account, "acp_1", 17, "Error 429: QUOTA_EXHAUSTED");
    let req = json!({
        "session_id": "ses_agy_restriction",
        "turn_id": 1,
        "model_config": { "provider": "antigravity", "model": "fake-model" },
        "prompt": "hello",
    });
    let restricted: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", req.clone())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(restricted.answer.is_empty());
    assert_eq!(restricted.error_code.as_deref(), Some("account_restricted"));
    assert!(restricted.error.unwrap().contains("HTTP 403"));
    assert_eq!(log.params_for("session/prompt").len(), 1);

    let fallback: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(fallback.error_code.as_deref(), Some("rate_limited"));
}
