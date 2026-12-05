use std::sync::Arc;

use nacho_contracts::agent::{ExternalTurnReq, ExternalTurnRes, PreTurnPayload};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;
use nacho_contracts::topics;
use serde_json::json;

use super::*;
use crate::{api, external_turn};

mod context_events;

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
        fresh: false,
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "fake-model".to_owned(),
            account_id: account_id.map(str::to_owned),
            api_key: None,
            base_url: None,
            max_tokens: None,
            reasoning_effort: None,
        },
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
async fn run_external_turn_projects_mcp_timing_for_run_prefixed_titles() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(FakeAcpLog {
        prompt_gate: Some(Arc::clone(&gate)),
        ..FakeAcpLog::default()
    });
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Run mcp_sandbox_read_file","rawInput":{"path":"a.rs"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed"}}),
    ]));
    let mut state = test_state(
        "ext_timing",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );
    state.mcp_addr = Some("127.0.0.1:1".parse().unwrap());
    let sid = "ses_timing";
    let (res, ()) = tokio::join!(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req(sid, "fake-agy", "check file", None, None),
        ),
        async {
            assert!(wait_for_method(&log, "session/prompt").await);
            let telemetry = state.mcp_registry.session_telemetry(sid).unwrap();
            telemetry.begin(crate::tool_telemetry::Invocation {
                name: "read_file".to_owned(),
                arguments: json!({"path":"a.rs"}),
            }).unwrap().set(crate::tool_telemetry::ToolCallTelemetry {
                ok: true,
                output: Some("contents".to_owned()),
                backend_used: Some("incus".to_owned()),
                duration_ms: 42,
                mcp_started_at_ms: 1_000,
                mcp_finished_at_ms: 1_043,
            }).unwrap();
            gate.notify_one();
        },
    );
    let _res: ExternalTurnRes = decode(res.unwrap()).unwrap();
    let events = host.session_events.lock().unwrap();
    let result = &events.iter().find(|e| e["kind"] == "tool_result").unwrap()["payload"];
    assert_eq!(result["name"], "Run mcp_sandbox_read_file");
    assert_eq!(result["result"]["output"], "contents");
    assert_eq!(result["backend_used"], "incus");
    assert_eq!(result["duration_ms"], 42);
    assert_eq!(result["mcp_started_at_ms"], 1_000);
    assert_eq!(result["mcp_finished_at_ms"], 1_043);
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
async fn explicit_default_account_uses_cli_account_discovery() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("ext_default", vec![FakeVendor::arc("fake-agy", true)], log);
    std::fs::create_dir_all(state.account_dir("fake-agy", "discovered")).unwrap();
    let _res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req(
                "ses_default",
                "fake-agy",
                "hi",
                Some(DEFAULT_ACCOUNT_ID),
                None,
            ),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        state.supervisor.get("ses_default").unwrap().account_id,
        "discovered"
    );
    assert!(!state.account_dir("fake-agy", DEFAULT_ACCOUNT_ID).exists());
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

    let err = api::dispatch(
        &state,
        &host,
        "run_external_turn",
        external_req("ses_sw", "fake-agy", "hi", Some("a1"), Some("")),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "rate_limited");
    assert!(!err.message.is_empty());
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
async fn cancel_requested_event_forwards_session_cancel() {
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
    api::on_event(
        &state,
        &*host,
        topics::AGENT_CANCEL_REQUESTED,
        json!({ "session_id": "ses_cx" }),
    )
    .await;

    let res: ExternalTurnRes = decode(task.await.unwrap().unwrap()).unwrap();
    assert_eq!(res.answer, "Stopped.");
    assert!(wait_for_method(&log, "session/cancel").await);
}

#[tokio::test]
async fn run_external_turn_stops_before_prepare_when_loop_already_cancelled() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    *host.loop_turn_detail.lock().unwrap() = Some("cancel requested".to_owned());
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "ext_pre_cancel",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );

    let res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req("ses_pre_cx", "fake-agy", "do not run", None, None),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.answer, "Stopped.");
    assert!(log.methods.lock().unwrap().is_empty());
}

#[tokio::test]
async fn run_external_turn_emits_pre_model_at_step_zero_and_prepends_prompt_diff() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let diff = "[System context updated]\n@@ -1,1 +1,1 @@\n-old\n+new";
    context_events::set_context(&host, [("  ", false), (diff, false), ("A steer", true)]);
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "ext_pre_model",
        vec![FakeVendor::arc("fake-agy", true)],
        Arc::clone(&log),
    );

    let _res: ExternalTurnRes = decode(
        api::dispatch(
            &state,
            &host,
            "run_external_turn",
            external_req("ses_pm", "fake-agy", "continue work", None, Some("base")),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    let pre_events: Vec<Value> = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| t == topics::AGENT_PRE_MODEL)
        .map(|(_, d)| d.clone())
        .collect();
    assert_eq!(pre_events.len(), 1);
    assert_eq!(pre_events[0]["session_id"], "ses_pm");
    assert_eq!(pre_events[0]["turn_id"], 1);
    assert_eq!(pre_events[0]["step"], 0);

    let prompts = log.params_for("session/prompt");
    assert_eq!(prompts.len(), 1);
    let sent = prompts[0]["prompt"][0]["text"].as_str().unwrap();
    assert_eq!(sent, format!("{diff}\n\nA steer\n\ncontinue work"));
    assert_eq!(context_events::logged_context(&host), [diff]);
}
