use dyna_accounts_contracts::{
    NativeSessionOwner, PromptDelivery, PromptOutcome, PromptRefusalReason,
    RESET_ACCOUNT_CONVERSATION, SESSION_BINDING, SessionBindingRes,
};
use nacho_contracts::agent::ExternalTurnRes;

use super::*;
use crate::api;
use crate::manifest::NS;
use crate::supervisor::{acp_sid_key, save_acp_session};

const SESSION: &str = "ses_handoff";
const PROVIDER: &str = "fake-agy";

async fn facts(state: &AgentCliState, host: &FakeHost) -> Result<SessionBindingRes, HostError> {
    decode(api::dispatch(state, host, SESSION_BINDING, json!({"session_id":SESSION})).await?)
}

async fn turn(
    state: &AgentCliState,
    host: &FakeHost,
    account: &str,
    model: &str,
    turn_id: u64,
) -> Result<ExternalTurnRes, HostError> {
    decode(
        api::dispatch(
            state,
            host,
            "run_external_turn",
            json!({
                "session_id": SESSION, "turn_id": turn_id, "prompt": "the composed prompt",
                "model_config": {"provider":PROVIDER, "account_id":account, "model":model}
            }),
        )
        .await?,
    )
}

async fn reset(state: &AgentCliState, host: &FakeHost, account: &str) -> Result<Value, HostError> {
    api::dispatch(
        state,
        host,
        RESET_ACCOUNT_CONVERSATION,
        json!({
            "session_id": SESSION, "provider_id": PROVIDER, "account_id": account,
        }),
    )
    .await
}

fn fake_state(log: &Arc<FakeAcpLog>) -> AgentCliState {
    test_state(
        "binding",
        vec![FakeVendor::arc(PROVIDER, true)],
        Arc::clone(log),
    )
}

fn owner(account_id: &str, native_session_id: &str) -> NativeSessionOwner {
    NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: account_id.to_owned(),
        native_session_id: native_session_id.to_owned(),
    }
}

fn delivery(turn_id: u64, outcome: PromptOutcome) -> Option<PromptDelivery> {
    Some(PromptDelivery::new(turn_id, outcome))
}

#[tokio::test]
async fn lookup_distinguishes_unknown_legacy_owners_from_failures() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = fake_state(&log);
    crate::host::kv_put(
        &host,
        NS,
        &acp_sid_key(SESSION),
        &json!({"account_id":"a", "acp_session_id":"legacy"}),
    )
    .await
    .unwrap();
    assert!(facts(&state, &host).await.unwrap().owner.is_none());
    *host.fail_accounts_list.lock().unwrap() = true;
    assert_eq!(
        facts(&state, &host).await.unwrap_err().code,
        "storage_error"
    );
    *host.fail_accounts_list.lock().unwrap() = false;
    seed_account(&host, "a", PROVIDER, true).await;
    assert_eq!(
        facts(&state, &host).await.unwrap().owner,
        Some(owner("a", "legacy"))
    );
    *host.fail_kv_get.lock().unwrap() = Some(acp_sid_key(SESSION));
    assert_eq!(
        facts(&state, &host).await.unwrap_err().code,
        "storage_error"
    );
    assert!(log.methods.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ambiguous_resume_and_restriction_never_open_a_replacement_or_submit() {
    for (code, message, expected) in [
        (-32002, "Resource not found", "acp_-32002"),
        (-32000, "conversation already in use", "acp_-32000"),
        (-32000, "outcome unknown", "acp_-32000"),
        (
            403,
            "HTTP 403 forbidden RESTRICTED_403",
            "account_restricted",
        ),
    ] {
        let host = FakeHost::new();
        save_acp_session(&host, SESSION, PROVIDER, "a", "prior")
            .await
            .unwrap();
        let log = Arc::new(FakeAcpLog {
            resume_rpc_error: Some(json!({"code":code,"message":message})),
            ..Default::default()
        });
        let state = fake_state(&log);
        assert_eq!(
            turn(&state, &host, "a", "small", 4)
                .await
                .unwrap()
                .error_code
                .as_deref(),
            Some(expected)
        );
        assert_eq!(log.params_for("session/resume")[0]["sessionId"], "prior");
        assert!(log.params_for("session/new").is_empty());
        assert!(log.params_for("session/prompt").is_empty());
        let binding = facts(&state, &host).await.unwrap();
        assert_eq!(binding.owner, Some(owner("a", "prior")));
        assert!(!binding.unusable);
        assert!(binding.abandoned_native.is_none());
        assert_eq!(
            binding.last_prompt,
            delivery(4, PromptOutcome::RefusedBeforePrompt)
        );
    }
}

#[tokio::test]
async fn restriction_is_reported_even_if_the_refusal_fact_cannot_be_saved() {
    let host = FakeHost {
        fail_refusal_write: true,
        ..FakeHost::new()
    };
    save_acp_session(&host, SESSION, PROVIDER, "a", "prior")
        .await
        .unwrap();
    let log = Arc::new(FakeAcpLog {
        resume_rpc_error: Some(json!({"code":403,"message":"RESTRICTED_403"})),
        ..Default::default()
    });
    let state = fake_state(&log);
    let res = turn(&state, &host, "a", "small", 3).await.unwrap();
    assert_eq!(res.error_code.as_deref(), Some("account_restricted"));
    assert_eq!(
        facts(&state, &host).await.unwrap().last_prompt,
        delivery(3, PromptOutcome::Uncertain)
    );
    assert!(log.params_for("session/prompt").is_empty());
}

#[tokio::test]
async fn cold_model_selection_refusal_never_sends_a_prompt_or_creates_an_owner() {
    for (prior, expected) in [
        (None, "acp_-32601"),
        (Some("prior"), "model_switch_unsupported"),
    ] {
        let host = FakeHost::new();
        if let Some(native) = prior {
            save_acp_session(&host, SESSION, PROVIDER, "a", native)
                .await
                .unwrap();
        }
        let log = Arc::new(FakeAcpLog {
            model_rpc_error: Mutex::new(Some(json!({"code":-32601,"message":"no such method"}))),
            ..Default::default()
        });
        let state = fake_state(&log);
        let res = turn(&state, &host, "a", "small", 1).await.unwrap();
        assert_eq!(res.error_code.as_deref(), Some(expected));
        let binding = facts(&state, &host).await.unwrap();
        assert_eq!(binding.owner, prior.map(|native| owner("a", native)));
        assert_eq!(binding.abandoned_native, binding.owner);
        assert_eq!(binding.unusable, prior.is_some());
        assert_eq!(log.params_for("session/set_config_option").len(), 1);
        assert!(log.params_for("session/prompt").is_empty());
    }
}

#[tokio::test]
async fn scoped_reset_preserves_abandonment_across_failed_replacements_and_checks_the_owner() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = fake_state(&log);
    turn(&state, &host, "a", "small", 1).await.unwrap();
    assert_eq!(
        facts(&state, &host).await.unwrap().last_prompt,
        delivery(1, PromptOutcome::Accepted)
    );
    reset(&state, &host, "a").await.unwrap();
    let expected = Some(owner("a", "acp_1"));
    let reset_facts = facts(&state, &host).await.unwrap();
    assert_eq!(reset_facts.abandoned_native, expected);
    assert!(reset_facts.owner.is_none());
    assert!(reset_facts.last_prompt.is_none());
    assert!(reset_facts.unusable);

    assert_failed_open_keeps_abandonment(&host, &expected).await;
    assert_eq!(
        turn(&state, &host, "a", "small", 1)
            .await
            .unwrap()
            .error_code
            .as_deref(),
        Some("same_native_id_returned")
    );
    let same_id = facts(&state, &host).await.unwrap();
    assert_eq!(
        same_id.last_prompt,
        Some(PromptDelivery {
            turn_id: 1,
            outcome: PromptOutcome::RefusedBeforePrompt,
            refusal_reason: Some(PromptRefusalReason::SameNativeIdReturned),
        })
    );
    assert_eq!(same_id.abandoned_native, expected);
    assert_eq!(log.params_for("session/prompt").len(), 1);

    turn(&state, &host, "b", "small", 1).await.unwrap();
    let fresh = facts(&state, &host).await.unwrap();
    assert_eq!(fresh.owner, Some(owner("b", "acp_1")));
    assert!(fresh.abandoned_native.is_none());
    assert!(!fresh.unusable);
    assert_eq!(log.params_for("session/prompt").len(), 2);
    assert_eq!(
        log.params_for("session/prompt")[1]["prompt"][0]["text"],
        "the composed prompt"
    );
}

async fn assert_failed_open_keeps_abandonment(
    host: &FakeHost,
    expected: &Option<NativeSessionOwner>,
) {
    let broken = Arc::new(FakeAcpLog {
        new_rpc_error: Some(json!({"code":-32000,"message":"could not open"})),
        ..Default::default()
    });
    let restarted = fake_state(&broken);
    assert_eq!(
        turn(&restarted, host, "a", "small", 1)
            .await
            .unwrap()
            .error_code
            .as_deref(),
        Some("acp_-32000")
    );
    assert_eq!(
        facts(&restarted, host).await.unwrap().abandoned_native,
        *expected
    );
    assert!(broken.params_for("session/prompt").is_empty());
}

#[tokio::test]
async fn unsupported_warm_model_switch_revokes_bearer_while_its_tool_call_is_held() {
    use super::mcp_and_accounts::post_mcp;
    use crate::boxed_mcp::{ISSUE, RunKey};
    use sha2::{Digest, Sha256};

    let gate = Arc::new(ToolInvokeGate::default());
    let host = Arc::new(FakeHost {
        tool_invoke_gate: Some(Arc::clone(&gate)),
        ..FakeHost::new()
    });
    let log = Arc::new(FakeAcpLog::default());
    let mut state = fake_state(&log);
    let server =
        spawn_sandbox_test_server(Arc::clone(&host), Arc::clone(&state.mcp_registry)).await;
    state.mcp_addr = Some(server.addr);
    state.boxed_mcp_base_url = Some(format!("http://{}", server.addr));
    turn(&state, &host, "a", "small", 1).await.unwrap();
    let frame = log.params_for("session/new");
    let local = &frame[0]["mcpServers"][0];
    let url = local["url"].as_str().unwrap();
    let bearer = local["headers"][0]["value"]
        .as_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let ping = json!({"jsonrpc":"2.0", "id":1, "method":"ping"});
    assert_eq!(post_mcp(url, bearer, ping.clone()).await.0, 200);
    const BOXED_BEARER: &str = "warm-switch-boxed-fixture";
    let key = RunKey {
        session_id: SESSION.into(),
        run_id: "warm-switch".into(),
    };
    api::dispatch(&state, &*host, ISSUE, json!({
        "session_id":SESSION, "run_id":key.run_id, "ttl_ms":10_000,
        "bearer_sha256":format!("{:x}", Sha256::digest(BOXED_BEARER)), "excluded_tools":["code_exec"]
    })).await.unwrap();
    *log.model_rpc_error.lock().unwrap() = Some(json!({"code":-32601,"message":"no such method"}));
    let held_call = hold_loopback_call(url.to_owned(), bearer.to_owned(), &gate).await;
    assert_warm_model_refusal(&state, &host).await;
    assert!(!held_call.is_finished());
    assert_eq!(post_mcp(url, bearer, ping).await.0, 401);
    assert!(
        state
            .mcp_registry
            .boxed
            .authorize(&key, BOXED_BEARER)
            .is_some()
    );
    gate.release.notify_one();
    let (status, response) = tokio::time::timeout(Duration::from_secs(5), held_call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(log.params_for("session/prompt").len(), 1);
    assert_eq!(log.params_for("session/new").len(), 1);
}

async fn hold_loopback_call(
    url: String,
    bearer: String,
    gate: &ToolInvokeGate,
) -> tokio::task::JoinHandle<(u16, Value)> {
    let call = tokio::spawn(async move {
        super::mcp_and_accounts::post_mcp(
            &url,
            &bearer,
            json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"read_file", "arguments":{"path":"fixture.txt"}},
            }),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    call
}

async fn assert_warm_model_refusal(state: &AgentCliState, host: &FakeHost) {
    assert!(facts(state, host).await.unwrap().in_flight);
    let refused = turn(state, host, "a", "large", 2).await.unwrap();
    assert_eq!(
        refused.error_code.as_deref(),
        Some("model_switch_unsupported")
    );
    let binding = facts(state, host).await.unwrap();
    assert_eq!(binding.owner, Some(owner("a", "acp_1")));
    assert_eq!(binding.abandoned_native, binding.owner);
    assert_eq!(
        binding.last_prompt,
        Some(PromptDelivery {
            turn_id: 2,
            outcome: PromptOutcome::RefusedBeforePrompt,
            refusal_reason: Some(PromptRefusalReason::ModelSwitchUnsupported),
        })
    );
    assert!(binding.unusable);
}

#[tokio::test]
async fn provider_owned_mcp_blocks_release_but_does_not_change_ownership() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = fake_state(&log);
    turn(&state, &host, "a", "small", 1).await.unwrap();
    let live = state.supervisor.get(SESSION).unwrap();
    live.in_flight_mcp.fetch_add(1, Ordering::SeqCst);
    assert!(facts(&state, &host).await.unwrap().in_flight);
    assert_eq!(
        reset(&state, &host, "a").await.unwrap_err().code,
        "provider_in_flight"
    );
    let binding = facts(&state, &host).await.unwrap();
    assert_eq!(binding.owner, Some(owner("a", "acp_1")));
    assert!(binding.abandoned_native.is_none());
    live.in_flight_mcp.fetch_sub(1, Ordering::SeqCst);
    reset(&state, &host, "a").await.unwrap();
}

#[tokio::test]
async fn only_current_prompt_output_or_terminal_success_proves_acceptance() {
    let status = json!({"update":{"sessionUpdate":"available_commands_update"}});
    let foreign = json!({"sessionId":"foreign","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"old output"}}});
    let text =
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"accepted"}}});
    let tool = json!({"update":{"sessionUpdate":"tool_call","title":"mcp_sandbox_read_file","toolCallId":"prompt-tool"}});
    let old_tool = json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"old-tool","status":"completed"}});
    for (updates, fails, expected) in [
        (
            vec![status, foreign, old_tool],
            true,
            PromptOutcome::Uncertain,
        ),
        (vec![text], true, PromptOutcome::Accepted),
        (vec![tool], true, PromptOutcome::Accepted),
        (vec![], false, PromptOutcome::Accepted),
    ] {
        let host = FakeHost::new();
        let log = Arc::new(FakeAcpLog {
            prompt_rpc_error: fails.then(|| json!({"code":-32000,"message":"TRANSIENT_503"})),
            ..Default::default()
        });
        log.prompt_outcomes.lock().unwrap().push_back(Ok(updates));
        let state = fake_state(&log);
        let result = turn(&state, &host, "a", "small", 17).await.unwrap();
        assert_eq!(result.error.is_some(), fails);
        assert_eq!(
            facts(&state, &host).await.unwrap().last_prompt,
            delivery(17, expected)
        );
        assert_eq!(log.params_for("session/prompt").len(), 1);
    }
}

#[tokio::test]
async fn failure_to_persist_attempt_or_fresh_handle_never_sends_a_prompt() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = fake_state(&log);
    *host.fail_kv_put.lock().unwrap() = Some(format!("last_prompt:{SESSION}"));
    assert_eq!(
        turn(&state, &host, "a", "small", 1).await.unwrap_err().code,
        "storage_error"
    );
    assert!(log.methods.lock().unwrap().is_empty());
    *host.fail_kv_put.lock().unwrap() = Some(acp_sid_key(SESSION));
    assert_eq!(
        turn(&state, &host, "a", "small", 1).await.unwrap_err().code,
        "storage_error"
    );
    assert_eq!(log.params_for("session/new").len(), 1);
    assert!(log.params_for("session/prompt").is_empty());
    let binding = facts(&state, &host).await.unwrap();
    assert_eq!(
        binding.last_prompt,
        delivery(1, PromptOutcome::RefusedBeforePrompt)
    );
    assert!(binding.owner.is_none());
}

#[tokio::test]
async fn dropped_local_submission_records_a_positive_drop_without_a_second_wire_prompt() {
    let host = FakeHost::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(FakeAcpLog {
        prompt_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });
    let state = fake_state(&log);
    gate.notify_one();
    turn(&state, &host, "a", "small", 1).await.unwrap();
    let live = state.supervisor.get(SESSION).unwrap();
    let (updates, _rx) = tokio::sync::mpsc::unbounded_channel();
    let prior = live
        .client
        .submit_prompt(
            "acp_1",
            crate::acp::PromptInput {
                text: "already active",
                images: &[],
            },
            updates,
        )
        .await
        .unwrap();
    let dropped = turn(&state, &host, "a", "small", 2).await.unwrap();
    assert!(dropped.error.is_some());
    assert_eq!(
        facts(&state, &host).await.unwrap().last_prompt,
        delivery(2, PromptOutcome::PromptDropped)
    );
    gate.notify_one();
    prior.await.unwrap();
    assert_eq!(log.params_for("session/prompt").len(), 2);
}

#[tokio::test]
async fn a_written_prompt_without_vendor_evidence_is_still_uncertain() {
    let host = FakeHost::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(FakeAcpLog {
        prompt_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });
    let state = fake_state(&log);
    let pending = turn(&state, &host, "a", "small", 2);
    tokio::pin!(pending);
    tokio::select! {
        result = &mut pending => panic!("unexpected completion: {result:?}"),
        seen = wait_for_method(&log, "session/prompt") => assert!(seen),
    }
    let binding = facts(&state, &host).await.unwrap();
    assert!(binding.in_flight);
    assert_eq!(binding.last_prompt, delivery(2, PromptOutcome::Uncertain));
    gate.notify_one();
    pending.await.unwrap();
    assert_eq!(
        facts(&state, &host).await.unwrap().last_prompt,
        delivery(2, PromptOutcome::Accepted)
    );
}

#[test]
fn old_delivery_records_have_no_refusal_reason() {
    let record = json!({"turn_id":9,"outcome":"refused_before_prompt"});
    let old: PromptDelivery = decode(record.clone()).unwrap();
    assert_eq!(
        old,
        PromptDelivery::new(9, PromptOutcome::RefusedBeforePrompt)
    );
    assert_eq!(encode(&old).unwrap(), record);
    let known = PromptDelivery {
        refusal_reason: Some(PromptRefusalReason::NativeSessionLost),
        ..old
    };
    assert_eq!(
        encode(&known).unwrap()["refusal_reason"],
        "native_session_lost"
    );
}
