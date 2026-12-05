use std::sync::Arc;

use nacho_contracts::agent::{ExternalTurnRes, ExternalTurnReq};
use nacho_contracts::llm::ModelConfig;
use serde_json::json;

use super::*;
use crate::api;

fn turn_req(session_id: &str) -> Value {
    encode(&ExternalTurnReq {
        session_id: session_id.to_owned(),
        turn_id: 1,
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
    let turn = api::dispatch(&state, &host, "run_external_turn", turn_req(sid));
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
