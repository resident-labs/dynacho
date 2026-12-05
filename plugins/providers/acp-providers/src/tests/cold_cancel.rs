use std::sync::Arc;

use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes};
use nacho_contracts::llm::ModelConfig;
use serde_json::json;

use super::*;
use crate::api;

fn turn_req(session_id: &str, turn_id: u64) -> Value {
    encode(&ExternalTurnReq {
        session_id: session_id.to_owned(),
        turn_id,
        prompt: "go".to_owned(),
        images: Vec::new(),
        system_prompt: None,
        model_config: ModelConfig {
            provider: "fake-agy".to_owned(),
            model: "fake-model".to_owned(),
            account_id: None,
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
    })
    .unwrap()
}

#[tokio::test]
async fn a_cancel_during_cold_startup_stops_the_turn_before_any_prompt() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let gate = Arc::new(ToolInvokeGate::default());
    let log = Arc::new(FakeAcpLog {
        new_gate: Some(Arc::clone(&gate)),
        ..FakeAcpLog::default()
    });
    let state = test_state(
        "cold_cancel",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    let sid = "ses_cold";
    let turn = api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 1));
    let (turn_res, ()) = tokio::join!(turn, async {
        gate.entered.notified().await;
        assert!(
            state.supervisor.get(sid).is_none(),
            "the CLI is still starting, so no supervisor client exists yet"
        );
        api::dispatch(&state, &host, "cancel_turn", json!({ "session_id": sid }))
            .await
            .unwrap();
        gate.release.notify_one();
    });

    assert!(
        !log.methods
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "session/prompt"),
        "a prompt was sent after the turn was cancelled during startup"
    );
    let res: ExternalTurnRes = decode(turn_res.unwrap()).unwrap();
    assert_eq!(res.answer, "Stopped.");
    assert_eq!(res.error, None);
}

#[tokio::test]
async fn a_cancel_while_no_prompt_runs_leaves_the_next_turn_running() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "idle_cancel",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    let sid = "ses_idle";
    let first: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 1))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first.error, None);
    assert!(state.supervisor.get(sid).is_some());

    api::dispatch(&state, &host, "cancel_turn", json!({ "session_id": sid }))
        .await
        .unwrap();

    let second: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 2))
            .await
            .unwrap(),
    )
    .unwrap();
    let prompts = log
        .methods
        .lock()
        .unwrap()
        .iter()
        .filter(|method| *method == "session/prompt")
        .count();
    assert_eq!(prompts, 2, "the turn after an idle cancel sent no prompt");
    assert_ne!(second.answer, "Stopped.");
    assert_eq!(second.error, None);
}


fn flush_test_log() -> Arc<FakeAcpLog> {
    let log = Arc::new(FakeAcpLog::default());
    *log.prompt_delay_ms.lock().unwrap() = 40;
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![json!({
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": { "text": "Checking." }
        }
    })]));
    log
}

fn method_count(log: &FakeAcpLog, method: &str) -> usize {
    log.methods
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| *seen == method)
        .count()
}

fn prompt_count(log: &FakeAcpLog) -> usize {
    method_count(log, "session/prompt")
}

async fn stop_twice_around_the_flush(
    host: &FakeHost,
    state: &AgentCliState,
    log: &Arc<FakeAcpLog>,
    sid: &str,
    fail_flush: bool,
) -> Result<Value, HostError> {
    let flush_gate = Arc::new(ToolInvokeGate::default());
    *host.flush_gate.lock().unwrap() = Some(Arc::clone(&flush_gate));
    let turn = api::dispatch(state, host, "run_external_turn", turn_req(sid, 1));
    let stopping = async {
        assert!(wait_for_method(log, "session/prompt").await);
        let first = api::dispatch(state, host, "cancel_turn", json!({ "session_id": sid }));
        tokio::join!(first, async {
            flush_gate.entered.notified().await;
            let second = api::dispatch(state, host, "cancel_turn", json!({ "session_id": sid }));
            tokio::join!(second, async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if fail_flush {
                    *host.fail_flush.lock().unwrap() = true;
                }
                flush_gate.release.notify_one();
            })
            .1
        })
        .1
    };
    tokio::join!(turn, stopping).0
}

#[tokio::test]
async fn a_second_stop_during_the_cancelled_flush_leaves_the_next_turn_running() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = flush_test_log();
    let state = test_state(
        "flush_stop",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    let sid = "ses_flush";
    let first = stop_twice_around_the_flush(&host, &state, &log, sid, false)
        .await
        .expect("the cancelled turn should settle");
    let first: ExternalTurnRes = decode(first).unwrap();
    assert_eq!(first.answer, "Stopped.");

    let second: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 2))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        prompt_count(&log),
        2,
        "the turn after a second stop sent no prompt"
    );
    assert_ne!(second.answer, "Stopped.");
    assert_eq!(second.error, None);
}

#[tokio::test]
async fn a_turn_that_errors_after_a_stop_leaves_the_next_turn_running() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = flush_test_log();
    let state = test_state(
        "flush_error",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    let sid = "ses_flush_error";
    let first = stop_twice_around_the_flush(&host, &state, &log, sid, true).await;
    assert!(
        first.is_err(),
        "the failed flush should end the turn with an error: {first:?}"
    );

    let second: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 2))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        prompt_count(&log),
        2,
        "the turn after the failed flush sent no prompt"
    );
    assert_ne!(second.answer, "Stopped.");
    assert_eq!(second.error, None);
}

#[tokio::test]
async fn a_cancel_during_a_warm_prepare_leaves_the_client_alive() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "warm_cancel",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    let sid = "ses_warm_cancel";
    let first: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 1))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first.error, None);
    assert!(
        state.supervisor.get(sid).is_some(),
        "the first turn should leave a warm client"
    );

    let gate = Arc::new(ToolInvokeGate::default());
    *host.abandoned_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let turn = api::dispatch(&state, &host, "run_external_turn", turn_req(sid, 2));
    let (turn_res, ()) = tokio::join!(turn, async {
        gate.entered.notified().await;
        api::dispatch(&state, &host, "cancel_turn", json!({ "session_id": sid }))
            .await
            .unwrap();
        gate.release.notify_one();
    });
    *host.abandoned_gate.lock().unwrap() = None;

    assert!(
        state.supervisor.get(sid).is_some(),
        "a stop during preparation killed the warm client"
    );
    let res: ExternalTurnRes = decode(turn_res.unwrap()).unwrap();
    assert_eq!(res.answer, "Stopped.");
    assert_eq!(res.error, None);
    assert_eq!(prompt_count(&log), 1, "the cancelled turn sent a prompt");
    assert_the_warm_client_serves_the_next_turn(&state, &host, &log, sid).await;
}

async fn assert_the_warm_client_serves_the_next_turn(
    state: &AgentCliState,
    host: &FakeHost,
    log: &FakeAcpLog,
    sid: &str,
) {
    let third: ExternalTurnRes = decode(
        api::dispatch(state, host, "run_external_turn", turn_req(sid, 3))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(third.error, None);
    assert_ne!(third.answer, "Stopped.");
    assert_eq!(
        prompt_count(log),
        2,
        "the turn after the cancelled prepare sent no prompt"
    );
    assert_eq!(
        method_count(log, "session/new"),
        1,
        "the turn after the cancelled prepare relaunched the client"
    );
    assert_eq!(
        method_count(log, "initialize"),
        1,
        "the turn after the cancelled prepare relaunched the client"
    );
}
