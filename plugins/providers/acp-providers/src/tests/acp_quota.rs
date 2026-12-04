use nacho_contracts::agent::ExternalTurnRes;
use rusqlite::Connection;

use super::*;
use crate::agy::{AgyVendor, config::APP_DATA_DIR, errors::parse_reset_at};
use crate::api;
use crate::vibe::VibeVendor;

const SESSION_ID: &str = "ses_acp_quota";
const STALE_QUOTA: &str = "Error 429: QUOTA_EXHAUSTED Resets in 8h";

#[tokio::test]
async fn agy_current_rpc_status_supplies_quota_and_its_own_reset() {
    let quota = run_error(
        agy(),
        json!({"code":429,"message":"Error 429: Resets in 100h54m. (retry_after_secs=42)"}),
        Some(STALE_QUOTA),
    )
    .await;
    assert_eq!(quota.error_code.as_deref(), Some("rate_limited"));
    let message = quota.error.unwrap();
    assert!(message.contains("Resets in 100h54m"));
    assert!(message.ends_with(" (retry_after_secs=363240)"), "{message}");
    assert_eq!(message.matches("retry_after_secs=").count(), 1);
}

#[tokio::test]
async fn agy_quota_without_valid_current_reset_has_no_retry_hint() {
    let quota = run_error(
        agy(),
        json!({"code":429,"message":"Quota reached. (retry_after_secs=42)"}),
        Some(STALE_QUOTA),
    )
    .await;
    assert_eq!(quota.error_code.as_deref(), Some("rate_limited"));
    let message = quota.error.unwrap();
    assert!(message.contains("Quota reached"));
    assert!(!message.contains("retry_after_secs="), "{message}");
}

#[tokio::test]
async fn agy_stale_step_and_generic_error_prose_cannot_pause_the_account() {
    let failure = run_error(
        agy(),
        json!({"code":-32603,"message":"Failed to parse quoted input 'Error 429: QUOTA_EXHAUSTED'"}),
        Some(STALE_QUOTA),
    )
    .await;
    assert_eq!(failure.error_code.as_deref(), Some("acp_turn_failed"));
    assert!(
        failure
            .error
            .unwrap()
            .contains("Failed to parse quoted input")
    );
}

#[tokio::test]
async fn agy_quota_prose_beats_the_generic_internal_retry_marker() {
    let failure = run_error(
        agy(),
        json!({"code":-32603,"message":"INTERNAL: QUOTA_EXHAUSTED"}),
        None,
    )
    .await;
    assert_eq!(failure.error_code.as_deref(), Some("acp_turn_failed"));
    assert_eq!(
        failure.error.as_deref(),
        Some("acp_-32603: INTERNAL: QUOTA_EXHAUSTED")
    );
}

#[tokio::test]
async fn explicit_current_403_wins_over_a_stale_quota_step() {
    let restriction = run_error(
        agy(),
        json!({"code":403,"message":"request blocked"}),
        Some(STALE_QUOTA),
    )
    .await;
    assert_eq!(
        restriction.error_code.as_deref(),
        Some("account_restricted")
    );
    assert!(restriction.error.unwrap().contains("request blocked"));
}

#[tokio::test]
async fn saved_restriction_still_stops_a_generic_agy_failure() {
    let restriction = run_error(
        agy(),
        json!({"code":-32603,"message":"INTERNAL"}),
        Some("VALIDATION_REQUIRED"),
    )
    .await;
    assert_eq!(
        restriction.error_code.as_deref(),
        Some("account_restricted")
    );
    assert_eq!(restriction.error.as_deref(), Some("VALIDATION_REQUIRED"));
}

#[tokio::test]
async fn vibe_rate_limit_code_has_no_reset_but_generic_budget_prose_is_not_quota() {
    let quota = run_error(
        vibe(),
        json!({"code":-31001,"message":"Rate limit exceeded for mistral (model: devstral-2). (retry_after_secs=403)","data":{"provider":"mistral","model":"devstral-2"}}),
        None,
    )
    .await;
    assert_eq!(quota.error_code.as_deref(), Some("rate_limited"));
    let message = quota.error.unwrap();
    assert!(message.contains("Rate limit exceeded"));
    assert!(!message.contains("retry_after_secs="), "{message}");

    let generic = run_error(
        vibe(),
        json!({"code":-32603,"message":"Monthly usage limit exceeded for this account; transport unavailable."}),
        None,
    )
    .await;
    assert_eq!(generic.error_code.as_deref(), Some("acp_turn_failed"));
    assert!(
        generic
            .error
            .unwrap()
            .contains("Monthly usage limit exceeded")
    );
}

#[test]
fn account_restriction_stems_take_precedence_over_both_vendor_quota_codes() {
    use crate::{agy, vibe};

    for message in [
        "VERIFICATION required",
        "Your account is restricted.",
        "Account suspended",
        "Account disabled",
        "Account banned",
        "Forbidden",
        "Terms of Service violation",
    ] {
        let agy_error = HostError::new("acp_429", message);
        let vibe_error = HostError::new("acp_-31001", message);
        assert_eq!(
            agy::errors::classify_error(&agy_error, 0),
            TurnErrorKind::Restricted {
                message: agy_error.to_string()
            }
        );
        assert_eq!(
            vibe::errors::classify_error(&vibe_error),
            TurnErrorKind::Restricted {
                message: vibe_error.to_string()
            }
        );
    }
}

#[test]
fn vibe_recognizes_explicit_status_codes_not_incidental_digits() {
    use crate::vibe::errors::classify_error;

    for text in ["403", "HTTP 403", "Error: 403", "status:403", "(code 403)"] {
        assert!(
            matches!(
                classify_error(&HostError::new("acp_-32603", text)),
                TurnErrorKind::Restricted { .. }
            ),
            "{text}"
        );
    }
    for text in ["500", "HTTP 503", "Error: 502", "status:503", "(code 504)"] {
        assert!(
            matches!(
                classify_error(&HostError::new("acp_-32603", text)),
                TurnErrorKind::Transient { .. }
            ),
            "{text}"
        );
    }
    for text in [
        "id 403",
        "step 503",
        "status 4031",
        "status -503",
        "retry_after_secs=403",
    ] {
        assert!(
            matches!(
                classify_error(&HostError::new("acp_-32603", text)),
                TurnErrorKind::Other { .. }
            ),
            "{text}"
        );
    }
}

#[tokio::test]
async fn stop_wins_over_a_quota_rpc_error_from_the_pending_prompt() {
    let host = Arc::new(FakeHost::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(FakeAcpLog {
        prompt_rpc_error: Some(json!({"code":429,"message":"Quota reached"})),
        prompt_gate: Some(Arc::clone(&gate)),
        ..FakeAcpLog::default()
    });
    let state = Arc::new(test_state("acp-quota-stop", vec![agy()], Arc::clone(&log)));
    let task = tokio::spawn({
        let (state, host) = (Arc::clone(&state), Arc::clone(&host));
        async move { run_prompt(&state, &host, "antigravity").await }
    });
    assert!(wait_for_method(&log, "session/prompt").await);
    let managed = state.supervisor.get(SESSION_ID).unwrap();
    let stop = tokio::spawn({
        let (state, host) = (Arc::clone(&state), Arc::clone(&host));
        async move {
            api::dispatch(
                &state,
                &*host,
                "cancel_external_turn",
                json!({"session_id":SESSION_ID}),
            )
            .await
            .unwrap();
        }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !managed.cancel_requested.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    gate.notify_one();
    let stopped = task.await.unwrap();
    stop.await.unwrap();
    assert!(wait_for_method(&log, "session/cancel").await);
    assert_eq!(stopped.answer, "Stopped.");
    assert_eq!(stopped.error_code, None);
    assert_eq!(log.params_for("session/prompt").len(), 1);
    assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
}

#[test]
fn reset_parser_checks_complete_duration_calendar_and_overflow() {
    let now = 1_700_000_000;
    assert_eq!(
        parse_reset_at("quotaResetTimeStamp:2023-11-14T22:13:22.5Z", now),
        Some(now + 3)
    );
    assert_eq!(parse_reset_at("retryDelay:25ms", now), Some(now + 1));
    for bad in [
        "quotaResetTimeStamp:2023-02-29T00:00:00Z",
        "quotaResetTimeStamp:2023-11-31T00:00:00Z",
        "quotaResetTimeStamp:2023-11-14T22:13:20Z",
        "quotaResetTimeStamp:2024-01-01T24:00:00Z",
        "quotaResetTimeStamp:2024-01-01T00:00:00.JUNKZ",
        "quotaResetTimeStamp:99999999999999-01-01T00:00:00Z",
        "retryDelay:0s",
        "retryDelay:-1s",
        "retryDelay:1hgarbage",
        "retryDelay:99999999999999999999999999h",
    ] {
        assert_eq!(parse_reset_at(bad, now), None, "{bad}");
    }
    assert_eq!(parse_reset_at("retryDelay:2s", i64::MAX - 1), None);
}

fn agy() -> Arc<dyn AcpVendor> {
    Arc::new(AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook"))
}

fn vibe() -> Arc<dyn AcpVendor> {
    Arc::new(VibeVendor::new(PathBuf::from("vibe-acp")))
}

async fn run_error(
    vendor: Arc<dyn AcpVendor>,
    error: Value,
    saved_step: Option<&str>,
) -> ExternalTurnRes {
    let host = FakeHost::new();
    let provider = vendor.provider().id;
    let log = Arc::new(FakeAcpLog {
        prompt_rpc_error: Some(error),
        ..FakeAcpLog::default()
    });
    let state = test_state("acp-quota", vec![vendor], Arc::clone(&log));
    if let Some(saved_step) = saved_step {
        let db = state
            .account_dir(&provider, "default")
            .join(APP_DATA_DIR)
            .join("conversations/acp_1.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_payload TEXT);",
        )
        .unwrap();
        conn.execute("INSERT INTO steps VALUES (1, 17, ?1)", [saved_step])
            .unwrap();
    }
    let result = run_prompt(&state, &host, &provider).await;
    assert!(result.answer.is_empty());
    assert_eq!(log.params_for("session/prompt").len(), 1);
    assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
    result
}

async fn run_prompt(state: &AgentCliState, host: &FakeHost, provider: &str) -> ExternalTurnRes {
    let req = json!({
        "session_id": SESSION_ID,
        "turn_id": 1,
        "model_config": { "provider": provider, "model": "fake-model" },
        "prompt": "hello",
    });
    decode(
        api::dispatch(state, host, "run_external_turn", req)
            .await
            .unwrap(),
    )
    .unwrap()
}
