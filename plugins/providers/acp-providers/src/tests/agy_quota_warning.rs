use nacho_contracts::agent::ExternalTurnRes;

use super::*;
use crate::agy::AgyVendor;
use crate::api;

const WARNING: &str = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 100h54m.";
const REASON: &str = concat!(
    "Antigravity reports that your individual quota was reached and will reset in 100h54m.",
    " (retry_after_secs=363240)",
);

#[tokio::test]
async fn standalone_warning_fails_even_when_the_acp_response_has_no_rpc_error() {
    for stop_reason in ["end_turn", "refusal"] {
        let host = FakeHost::new();
        let updates = vec![
            chunk("⚠\u{fe0f} Individual quota reached. Please upgrade your subscription"),
            chunk(" to increase your limits. Resets in 100h"),
            chunk("54m."),
        ];
        assert_quota_failure(run_prompt(&host, stop_reason, updates).await);
        assert!(host.session_events.lock().unwrap().is_empty());
        assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
    }
}

#[tokio::test]
async fn quoting_the_warning_does_not_fail_the_turn() {
    let host = FakeHost::new();
    let answer = format!("The log says: `{WARNING}`");
    let turn = run_prompt(&host, "end_turn", vec![chunk(&answer)]).await;
    assert_eq!(turn.answer, answer);
    assert_eq!(turn.error, None);
}

#[tokio::test]
async fn cancellation_keeps_ordinary_partial_text_but_not_the_warning() {
    let host = FakeHost::new();
    let turn = run_prompt(&host, "cancelled", vec![chunk(WARNING)]).await;
    assert_eq!(turn.answer, "Stopped.");
    assert_eq!(turn.error, None);
    assert!(host.session_events.lock().unwrap().is_empty());

    let turn = run_prompt(&host, "cancelled", vec![chunk("Still working.")]).await;
    assert_eq!(turn.answer, "Stopped.");
    assert_eq!(turn.error, None);
    let events = host.session_events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "assistant_message");
    assert_eq!(events[0]["payload"]["content"], "Still working.");
}

#[tokio::test]
async fn quota_warning_after_a_tool_keeps_the_tool_events_but_is_not_an_answer() {
    let host = FakeHost::new();
    let updates = vec![
        chunk("Checking."),
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"mcp_sandbox_read_file","rawInput":{"path":"file.txt"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":"ok"}}),
        chunk(WARNING),
    ];
    assert_quota_failure(run_prompt(&host, "end_turn", updates).await);
    let events = host.session_events.lock().unwrap();
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["assistant_message", "tool_call", "tool_result"]);
    assert_eq!(events[0]["payload"]["content"], "Checking.");
}

#[tokio::test]
async fn an_invalid_countdown_does_not_match_the_warning() {
    let host = FakeHost::new();
    let answer = WARNING.replace("100h54m", "100h54m plus a day");
    let turn = run_prompt(&host, "end_turn", vec![chunk(&answer)]).await;
    assert_eq!(turn.answer, answer);
    assert_eq!(turn.error, None);
}

fn assert_quota_failure(turn: ExternalTurnRes) {
    assert!(turn.answer.is_empty());
    assert_eq!(turn.error.as_deref(), Some(REASON));
    assert_eq!(turn.error_code.as_deref(), Some("rate_limited"));
}

fn chunk(text: &str) -> Value {
    json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}})
}

async fn run_prompt(
    host: &FakeHost,
    stop_reason: &'static str,
    updates: Vec<Value>,
) -> ExternalTurnRes {
    let log = Arc::new(FakeAcpLog {
        prompt_stop_reason: Some(stop_reason),
        ..FakeAcpLog::default()
    });
    log.prompt_outcomes.lock().unwrap().push_back(Ok(updates));
    let vendor = Arc::new(AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook"));
    let state = test_state("agy-quota-warning", vec![vendor], Arc::clone(&log));
    let req = json!({
        "session_id": "ses_agy_quota_warning",
        "turn_id": 1,
        "model_config": { "provider": "antigravity", "model": "fake-model" },
        "prompt": "hello",
    });
    let result = api::dispatch(&state, host, "run_external_turn", req)
        .await
        .unwrap();
    assert_eq!(log.params_for("session/prompt").len(), 1);
    decode(result).unwrap()
}
