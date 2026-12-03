use std::sync::Arc;

use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes, PreTurnPayload};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::topics;
use serde_json::json;

use super::*;
use crate::{api, external_turn};

fn external_req(
    session_id: &str,
    provider: &str,
    prompt: &str,
    account_id: Option<&str>,
    system_prompt: Option<&str>,
) -> Value {
    encode(&ExternalTurnReq {
        session_id: session_id.to_owned(),
        turn_id: 1,
        prompt: prompt.to_owned(),
        images: Vec::new(),
        system_prompt: system_prompt.map(str::to_owned),
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "fake-model".to_owned(),
            account_id: None,
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        account_id: account_id.map(str::to_owned),
    })
    .unwrap()
}

fn pre_turn_payload(provider: &str) -> PreTurnPayload {
    PreTurnPayload {
        session_id: "ses_pre".to_owned(),
        turn_id: 1,
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "fake-model".to_owned(),
            account_id: None,
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        account_id: None,
        external_loop_service: None,
        abort_reason: None,
    }
}

#[test]
fn pre_turn_sets_external_loop_service_only_for_registered_vendors() {
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("pre_turn", vec![FakeVendor::arc("fake-agy", true)], log);

    let matched: PreTurnPayload = decode(
        external_turn::on_pre_turn(&state, encode(&pre_turn_payload("fake-agy")).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(matched.external_loop_service.as_deref(), Some(SERVICE));

    let unmatched: PreTurnPayload = decode(
        external_turn::on_pre_turn(&state, encode(&pre_turn_payload("other-http")).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unmatched.external_loop_service, None);

    let mut already_routed = pre_turn_payload("fake-agy");
    already_routed.external_loop_service = Some("service.custom_loop".to_owned());
    let preserved: PreTurnPayload = decode(
        external_turn::on_pre_turn(&state, encode(&already_routed).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        preserved.external_loop_service.as_deref(),
        Some("service.custom_loop")
    );

    let mut aborted = pre_turn_payload("fake-agy");
    aborted.abort_reason = Some("pool_exhausted".to_owned());
    let aborted_out: PreTurnPayload =
        decode(external_turn::on_pre_turn(&state, encode(&aborted).unwrap()).unwrap()).unwrap();
    assert_eq!(aborted_out.external_loop_service, None);
    assert_eq!(aborted_out.abort_reason.as_deref(), Some("pool_exhausted"));
}

#[tokio::test]
async fn run_external_turn_projects_tools_and_delegates_outer_lifecycle() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Checking."}}}),
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"mcp_sandbox_read_file","rawInput":{"path":"a.rs"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":"ok"}}),
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Done "}}}),
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"now."}}}),
    ]));
    let state = test_state("ext_turn", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req(
                "ses_ext",
                "fake-agy",
                "check file",
                None,
                Some("system from durable-loop"),
            ),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.answer, "Done now.");
    assert_eq!(res.error, None);
    assert_eq!(res.error_code, None);

    let events = host.session_events.lock().unwrap().clone();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["assistant_message", "tool_call", "tool_result"]);
    assert_eq!(events[0]["payload"]["content"], "Checking.");

    let emitted_topics: Vec<String> = host
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|(t, _)| t.clone())
        .collect();
    assert!(!emitted_topics.iter().any(|t| t == topics::AGENT_DONE));
    assert!(!emitted_topics.iter().any(|t| t == topics::AGENT_SYSTEM_PROMPT));

    let new_params = log.params_for("session/new");
    assert_eq!(new_params.len(), 1);
    assert_eq!(
        new_params[0]["_meta"]["systemPrompt"],
        json!("system from durable-loop")
    );
}

#[tokio::test]
async fn run_external_turn_honors_pre_turn_account_id() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"ok"}}}),
    ]));
    let state = test_state("ext_acct", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req(
                "ses_acct",
                "fake-agy",
                "hi",
                Some("acct_from_hook"),
                Some(""),
            ),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.answer, "ok");
    assert!(host.calls_to(ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT).is_empty());
    let managed = state.supervisor.get("ses_acct").unwrap();
    assert_eq!(managed.account_id, "acct_from_hook");
}

#[tokio::test]
async fn run_external_turn_returns_structured_rate_limited_without_reporting_to_pool() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("QUOTA_RESET:1700003600".to_owned()));
    let state = test_state("ext_switch", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req("ses_sw", "fake-agy", "hi", Some("a1"), Some("")),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.error_code.as_deref(), Some("rate_limited"));
    assert!(res.error.is_some());
    assert!(host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME).is_empty());
    assert!(host.calls_to(ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT).is_empty());
    assert!(
        !host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(t, _)| t == topics::AGENT_DONE)
    );
}

#[tokio::test]
async fn cancel_external_turn_forwards_session_cancel() {
    let host = Arc::new(FakeHost::new());
    seed_account(&host, "a1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    *log.prompt_delay_ms.lock().unwrap() = 30;
    let state = Arc::new(test_state(
        "ext_cancel",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    ));

    let run_state = Arc::clone(&state);
    let run_host = Arc::clone(&host);
    let task = tokio::spawn(async move {
        api::dispatch(
            &run_state,
            &*run_host,
            "run_external_turn",
            external_req("ses_cx", "fake-agy", "slow", None, Some("")),
        )
        .await
    });

    assert!(wait_for_method(&log, "session/prompt").await);
    api::dispatch(
        &state,
        &*host,
        "cancel_external_turn",
        json!({ "session_id": "ses_cx" }),
    )
    .await
    .unwrap();

    let res: ExternalTurnRes = decode(task.await.unwrap().unwrap()).unwrap();
    assert_eq!(res.answer, "Stopped.");
    assert_eq!(res.error, None);
    assert!(wait_for_method(&log, "session/cancel").await);
}

#[tokio::test]
async fn run_external_turn_attaches_mcp_telemetry_to_tool_result_events() {
    let host = Arc::new(FakeHost::new());
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    *log.prompt_delay_ms.lock().unwrap() = 50;
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Run mcp_sandbox_run_command","rawInput":{"command":"date"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":null}}),
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"done"}}}),
    ]));
    let state = Arc::new(test_state("ext_timing", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log)));
    let (run_state, run_host) = (Arc::clone(&state), Arc::clone(&host));
    let task = tokio::spawn(async move {
        api::dispatch(&run_state, &*run_host, "run_external_turn", external_req("ses_ext_t", "fake-agy", "probe", None, Some(""))).await
    });

    assert!(wait_for_method(&log, "session/prompt").await);
    let queue = state.mcp_registry.session_telemetry("ses_ext_t").unwrap();
    queue.lock().unwrap().push_back(crate::mcp::ToolCallTelemetry {
        name: "run_command".to_owned(),
        backend_used: Some("incus".to_owned()),
        duration_ms: 850,
        mcp_setup_ms: 5,
        backend_ms: 845,
        started_at_ms: 1_796_316_762_000,
        finished_at_ms: 1_796_316_762_850,
        in_flight: 1,
        target: Some("sandbox".to_owned()),
    });

    let res: ExternalTurnRes = decode(task.await.unwrap().unwrap()).unwrap();
    assert_eq!(res.answer, "done");
    let first = host.session_events.lock().unwrap().iter()
        .find(|e| e["kind"] == "tool_result").cloned().unwrap();
    assert_eq!(first["payload"]["duration_ms"], 850);
    assert_eq!(first["payload"]["backend_used"], "incus");
    assert_eq!(first["payload"]["timing"]["backend_ms"], 845);
    assert_eq!(first["payload"]["timing"]["target"], "sandbox");
}

#[tokio::test]
async fn run_external_turn_resets_stale_mcp_telemetry_between_turns() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![]));
    let state = test_state("ext_reset", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));
    let _ = api::dispatch(&state, &host, "run_external_turn", external_req("ses_ext_r", "fake-agy", "t1", None, Some(""))).await.unwrap();

    let queue = state.mcp_registry.session_telemetry("ses_ext_r").unwrap();
    queue.lock().unwrap().push_back(crate::mcp::ToolCallTelemetry {
        name: "run_command".to_owned(),
        backend_used: Some("stale".to_owned()),
        duration_ms: 999,
        ..Default::default()
    });
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_2","title":"Run mcp_sandbox_run_command","rawInput":{"command":"date"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_2","status":"completed","rawOutput":null}}),
    ]));
    let _ = api::dispatch(&state, &host, "run_external_turn", external_req("ses_ext_r", "fake-agy", "t2", None, Some(""))).await.unwrap();

    let res = host.session_events.lock().unwrap().iter()
        .find(|e| e["kind"] == "tool_result").cloned().unwrap();
    assert!(res["payload"].get("duration_ms").is_none());
    assert!(res["payload"].get("backend_used").is_none());
}
