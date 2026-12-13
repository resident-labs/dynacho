use dyna_accounts_contracts::{PromptDelivery, PromptOutcome, SESSION_BINDING, SessionBindingRes};

use super::*;

const SESSION: &str = "ses_context";
const DIFF: &str = "[System context updated]\n@@ -1,1 +1,1 @@\n-before\n+after";

pub(super) fn set_context<const N: usize>(host: &FakeHost, messages: [(&str, bool); N]) {
    *host.pre_model_messages.lock().unwrap() = messages
        .into_iter()
        .map(|(content, visible)| PreModelMessage {
            continuation: Default::default(),
            content: content.to_owned(),
            visible,
            expire_on_compact: false,
            images: Vec::new(),
            attachments: Vec::new(),
        })
        .collect();
}

pub(super) fn logged_context(host: &FakeHost) -> Vec<String> {
    host.session_events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "context_message")
        .map(|event| {
            assert_eq!(event["payload"]["role"], "user");
            event["payload"]["content"].as_str().unwrap().to_owned()
        })
        .collect()
}

async fn run_context_turn(
    state: &AgentCliState,
    host: &FakeHost,
    turn_id: u64,
) -> Result<ExternalTurnRes, HostError> {
    let mut req = external_req(SESSION, "fake-agy", "continue", Some("acct_1"), None);
    req["turn_id"] = json!(turn_id);
    api::dispatch(state, host, "run_external_turn", req)
        .await
        .map(|val| decode(val).unwrap())
}

#[tokio::test]
async fn transient_prompt_failure_is_uncertain_and_does_not_retry() {
    let host = FakeHost::new();
    set_context(&host, [(DIFF, false)]);
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("TRANSIENT_503".to_owned()));
    let state = test_state(
        "context_retry",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );

    let err = run_context_turn(&state, &host, 1).await.unwrap_err();
    assert_eq!(err.code, "acp_turn_failed");
    let binding: SessionBindingRes = decode(
        api::dispatch(
            &state,
            &host,
            SESSION_BINDING,
            json!({"session_id": SESSION}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        binding.last_prompt,
        Some(PromptDelivery::new(1, PromptOutcome::Uncertain))
    );

    let attempts = log.params_for("session/prompt");
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0]["prompt"][0]["text"],
        format!("{DIFF}\n\ncontinue")
    );
    assert_eq!(logged_context(&host), [DIFF]);
}

#[tokio::test]
async fn restored_acp_session_keeps_history_and_logs_only_new_context() {
    let host = FakeHost::new();
    let vendor = FakeVendor::arc("fake-agy", true);
    let first_log = Arc::new(FakeAcpLog::default());
    let first = test_state(
        "context_before_restart",
        vec![Arc::clone(&vendor)],
        first_log,
    );
    set_context(&host, [(DIFF, false)]);
    run_context_turn(&first, &host, 1).await.unwrap();
    first.supervisor.stop_all().await;
    drop(first);

    let restarted_log = Arc::new(FakeAcpLog::default());
    let restarted = test_state(
        "context_after_restart",
        vec![vendor],
        Arc::clone(&restarted_log),
    );
    set_context(&host, []);
    run_context_turn(&restarted, &host, 2).await.unwrap();
    assert_eq!(restarted_log.params_for("session/resume").len(), 1);
    assert_eq!(
        restarted_log.params_for("session/prompt")[0]["prompt"][0]["text"],
        "continue"
    );
    assert_eq!(logged_context(&host), [DIFF]);

    let new_context = "[Dyna context updated]\nChanged live context";
    set_context(&host, [(new_context, false)]);
    run_context_turn(&restarted, &host, 3).await.unwrap();
    assert_eq!(logged_context(&host), [DIFF, new_context]);
}
