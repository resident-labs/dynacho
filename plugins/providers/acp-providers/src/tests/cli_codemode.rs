use dyna_accounts_contracts::{PromptDelivery, PromptOutcome, RESET_ACCOUNT_CONVERSATION};
use dyna_session_contracts::TOPIC_ACP_TOOL_ADMISSION;
use nacho_contracts::agent::ExternalTurnRes;
use nacho_contracts::providers::DEFAULT_ACCOUNT_ID;

use super::mcp_and_accounts::post_mcp;
use super::*;
use crate::api::dispatch;
use crate::boxed_mcp::TOOL_EXCLUSIONS;

const SID: &str = "ses_cli_modes";
const PROVIDER: &str = "capable-cli";

fn state(log: &Arc<FakeAcpLog>) -> AgentCliState {
    let vendor = Arc::new(FakeVendor {
        id: PROVIDER.into(),
        mid_turn_steer: false,
        use_prompt_meta: true,
        capabilities: vec![
            ProviderCapability::CliCodemodeOnly,
            ProviderCapability::QuotaHandoff,
        ],
    });
    let mut state = test_state(
        "cli-codemode",
        vec![vendor, FakeVendor::arc("other", false)],
        Arc::clone(log),
    );
    state.require_rooms_admission = true;
    state
}

pub(super) fn tool_declarations(host: &FakeHost, mut out: Value) -> Value {
    if let Some(description) = host.code_description.lock().unwrap().as_deref()
        && let Some(tool) = out["tools"]
            .as_array_mut()
            .and_then(|tools| tools.iter_mut().find(|tool| tool["name"] == "code_exec"))
    {
        tool["description"] = json!(description);
        out["boxed_tool"] = json!("code_exec");
    }
    out
}

pub(super) fn admission_response(host: &FakeHost, mut read: Value) -> Result<Value, HostError> {
    if let Some(response) = host.acp_admission_reply.lock().unwrap().clone() {
        read.as_object_mut()
            .unwrap()
            .extend(response?.as_object().unwrap().clone());
    }
    Ok(read)
}

fn selection(host: &FakeHost, direct_tool: Option<&str>) {
    *host.acp_admission_reply.lock().unwrap() = Some(Ok(
        json!({"selection":{"state":"admitted", "direct_tool":direct_tool}}),
    ));
}

async fn turn(
    state: &AgentCliState,
    host: &FakeHost,
    (sid, provider, account): (&str, &str, Option<&str>),
    id: u64,
) -> Result<ExternalTurnRes, HostError> {
    decode(
        dispatch(
            state,
            host,
            "run_external_turn",
            json!({
                "session_id": sid,
                "turn_id": id,
                "prompt": format!("request {id}"),
                "model_config": { "provider": provider, "model":"mock", "account_id": account }
            }),
        )
        .await?,
    )
}

async fn run(
    state: &AgentCliState,
    host: &FakeHost,
    id: u64,
) -> Result<ExternalTurnRes, HostError> {
    turn(state, host, (SID, PROVIDER, Some("account-a")), id).await
}

async fn reset(state: &AgentCliState, host: &FakeHost) -> Result<Value, HostError> {
    dispatch(
        state,
        host,
        RESET_ACCOUNT_CONVERSATION,
        json!({
            "session_id": SID, "provider_id": PROVIDER, "account_id": "account-a"
        }),
    )
    .await
}

#[tokio::test]
async fn missing_or_failed_authority_does_not_touch_live_prompt_evidence() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let state = state(&log);
    selection(&host, None);
    run(&state, &host, 1).await.unwrap();
    let expected = Some(PromptDelivery::new(1, PromptOutcome::Accepted));
    let no_account = json!({"selection":{"state":"admitted", "direct_tool":null}});
    let mismatch = "acp_admission_mismatch";
    for (response, code) in [
        (None, "acp_admission_unanswered"),
        (Some(Ok(no_account)), mismatch),
        (
            Some(Err(HostError::new(mismatch, "stale record"))),
            mismatch,
        ),
        (
            Some(Ok(
                json!({"session_id":"wrong-session", "selection":{"state":"admitted", "direct_tool":null}}),
            )),
            mismatch,
        ),
        (
            Some(Ok(
                json!({"loop_turn_id":1, "selection":{"state":"unmanaged"}}),
            )),
            mismatch,
        ),
    ] {
        *host.acp_admission_reply.lock().unwrap() = response;
        assert_eq!(
            turn(&state, &host, (SID, PROVIDER, None), 2)
                .await
                .unwrap_err()
                .code,
            code
        );
        let binding = crate::session_binding::read(
            &state.supervisor,
            &host,
            dyna_accounts_contracts::SessionBindingReq {
                session_id: SID.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(binding.last_prompt, expected);
        assert_eq!(log.params_for("session/prompt").len(), 1);
        let events = host.events.lock().unwrap();
        let (_, read) = events
            .iter()
            .rev()
            .find(|(topic, _)| topic == TOPIC_ACP_TOOL_ADMISSION)
            .unwrap();
        assert_eq!(read["account_id"], Value::Null);
        assert_eq!(read["selection"]["state"], "unresolved");
    }
}

#[tokio::test]
async fn only_capable_composed_dispatches_require_rooms() {
    let host = FakeHost::new();
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    turn(&state, &host, ("ses_unsupported_cli", "other", None), 1)
        .await
        .unwrap();
    state.require_rooms_admission = false;
    run(&state, &host, 2).await.unwrap();
    assert!(
        !host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(topic, _)| topic == TOPIC_ACP_TOOL_ADMISSION)
    );
    state.require_rooms_admission = true;
    *host.acp_admission_reply.lock().unwrap() =
        Some(Ok(json!({"selection":{"state":"unmanaged"}})));
    std::fs::create_dir_all(state.account_dir(PROVIDER, "account-a")).unwrap();
    turn(&state, &host, (SID, PROVIDER, Some(DEFAULT_ACCOUNT_ID)), 3)
        .await
        .unwrap();
    assert_eq!(state.supervisor.get(SID).unwrap().account_id, "account-a");
    assert_eq!(log.params_for("session/prompt").len(), 3);
    assert!(
        host.calls_to(RUNTIMES_SERVICE, METHOD_SANDBOX_ENSURE)
            .is_empty()
    );
}

async fn start_bridge(state: &mut AgentCliState, host: &Arc<FakeHost>) -> TestSandboxServer {
    let server = spawn_sandbox_test_server(Arc::clone(host), Arc::clone(&state.mcp_registry)).await;
    state.mcp_addr = Some(server.addr);
    state.boxed_mcp_base_url = Some(format!("http://{}", server.addr));
    host.tool_defs.lock().unwrap().push(
        json!({"name":"code_exec", "description":"Run code", "parameters":{"type":"object"}}),
    );
    *host.code_description.lock().unwrap() = Some("Run code and discover tools.*".into());
    server
}

fn descriptor(log: &FakeAcpLog, index: usize) -> Value {
    log.params_for("session/new")[index]["mcpServers"][0].clone()
}

async fn rpc(server: &Value, method: &str, params: Value) -> (u16, Value) {
    let url = server["url"].as_str().unwrap();
    let token = server["headers"][0]["value"]
        .as_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    post_mcp(
        url,
        token,
        json!({"jsonrpc":"2.0", "id":7, "method":method, "params":params}),
    )
    .await
}

#[tokio::test]
async fn admitted_narrow_cli_has_only_the_enriched_tool_and_does_not_probe_extras() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let extra = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    host.extra_mcp_servers.lock().unwrap().push(json!({"name":"extra", "type":"http", "url":format!("http://{}", extra.local_addr().unwrap())}));
    *host.mcp_exclusions.lock().unwrap() = vec!["excluded*".into()];
    selection(&host, Some("code_exec"));
    run(&state, &host, 1).await.unwrap();
    assert_eq!(
        log.params_for("session/new")[0]["mcpServers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let local = descriptor(&log, 0);
    assert_eq!(local["name"], "sandbox");
    assert!(
        tokio::time::timeout(Duration::from_millis(25), extra.accept())
            .await
            .is_err()
    );
    let (_, listed) = rpc(&local, "tools/list", Value::Null).await;
    assert_eq!(
        listed["result"]["tools"],
        json!([{
            "name":"code_exec", "description":"Run code and discover tools.*", "inputSchema":{"type":"object"}
        }])
    );
    assert!(host.events.lock().unwrap().iter().any(|(topic, body)| {
        topic == dyna_session_contracts::TOPIC_TOOL_DECLARATIONS
            && body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "read_file")
    }));
    let (_, denied) = rpc(&local, "tools/call", json!({"name":"read_file"})).await;
    assert!(
        denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not declared")
    );
    assert!(host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
    let (_, call) = rpc(
        &local,
        "tools/call",
        json!({"name":"code_exec", "arguments":{"code":"return 1"}}),
    )
    .await;
    assert_eq!(call["result"]["isError"], false);
    assert_eq!(
        dispatch(&state, &*host, TOOL_EXCLUSIONS, json!({"session_id": SID}))
            .await
            .unwrap(),
        json!(["excluded*"])
    );
}

#[tokio::test]
async fn narrow_launch_refuses_removed_or_replaced_descriptors_and_missing_or_excluded_tools() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    selection(&host, Some("code_exec"));
    for replaced in [
        vec![],
        vec![json!({"name":"sandbox", "type":"http", "url":"http://127.0.0.1:1"})],
    ] {
        *host.mcp_server_override.lock().unwrap() = Some(replaced);
        assert_eq!(
            run(&state, &host, 1).await.unwrap_err().code,
            "cli_tool_bridge_unavailable"
        );
    }
    *host.mcp_server_override.lock().unwrap() = None;
    *host.mcp_exclusions.lock().unwrap() = vec!["code*".into()];
    assert_eq!(
        run(&state, &host, 2).await.unwrap_err().code,
        "tool_excluded"
    );
    host.mcp_exclusions.lock().unwrap().clear();
    *host.code_description.lock().unwrap() = None;
    assert_eq!(
        run(&state, &host, 3).await.unwrap_err().code,
        "tool_unavailable"
    );
    assert!(log.params_for("session/new").is_empty());
    assert!(log.params_for("session/prompt").is_empty());
}

#[tokio::test]
async fn a_reused_narrow_session_requires_the_boxed_contribution_again() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    selection(&host, Some("code_exec"));
    run(&state, &host, 1).await.unwrap();
    *host.code_description.lock().unwrap() = None;
    assert_eq!(
        run(&state, &host, 2).await.unwrap_err().code,
        "tool_unavailable"
    );
    assert_eq!(log.params_for("session/prompt").len(), 1);
}

#[tokio::test]
async fn pending_cli_bearers_can_list_but_cannot_invoke_tools() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    for (direct_tool, name) in [(None, "read_file"), (Some("code_exec"), "code_exec")] {
        let (servers, pending) = crate::mcp_launch::prepare(
            &state,
            &*host,
            &state.vendors[PROVIDER],
            (SID, direct_tool),
            "pending-test-token".into(),
        )
        .await
        .unwrap();
        let local = &servers[0];
        assert_eq!(rpc(local, "initialize", Value::Null).await.0, 200);
        let (_, list) = rpc(local, "tools/list", Value::Null).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == name));
        if direct_tool.is_some() {
            assert_eq!(tools.len(), 1);
        }
        let (_, denied) = rpc(local, "tools/call", json!({"name":name})).await;
        assert!(
            denied["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not ready")
        );
        assert!(host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
        drop(pending);
        assert_eq!(rpc(local, "ping", Value::Null).await.0, 401);
    }
}

#[tokio::test]
async fn replacing_a_pending_registration_is_only_allowed_between_ordinary_launches() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let vendor = &state.vendors[PROVIDER];
    for (old, new) in [
        (None, None),
        (None, Some("code_exec")),
        (Some("code_exec"), None),
    ] {
        let (old_servers, old_pending) = crate::mcp_launch::prepare(
            &state,
            &*host,
            vendor,
            (SID, old),
            "older-credential".into(),
        )
        .await
        .unwrap();
        let replacement = crate::mcp_launch::prepare(
            &state,
            &*host,
            vendor,
            (SID, new),
            "newer-credential".into(),
        )
        .await;
        if old.is_none() && new.is_none() {
            let (new_servers, new_pending) = replacement.unwrap();
            drop(old_pending);
            assert_eq!(rpc(&old_servers[0], "ping", Value::Null).await.0, 401);
            assert_eq!(rpc(&new_servers[0], "ping", Value::Null).await.0, 200);
            drop(new_pending);
            assert_eq!(rpc(&new_servers[0], "ping", Value::Null).await.0, 401);
        } else {
            let Err(error) = replacement else {
                panic!("narrow pending launch was replaced")
            };
            assert_eq!(error.code, "provider_in_flight");
            assert_eq!(rpc(&old_servers[0], "ping", Value::Null).await.0, 200);
            drop(old_pending);
        }
    }
}

#[tokio::test]
async fn busy_retirement_preserves_the_registry_until_an_ordinary_reset_can_replace_it() {
    use crate::mcp::CliRetirement::{RequireIdle, VerifiedReset};
    use dyna_accounts_contracts::NativeSessionOwner;

    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    let owner = NativeSessionOwner {
        provider_id: PROVIDER.to_owned(),
        account_id: "account-a".to_owned(),
        native_session_id: "original".to_owned(),
    };
    let wrong = NativeSessionOwner {
        native_session_id: "different".to_owned(),
        ..owner.clone()
    };
    for (direct_tool, retirement, expected, error) in [
        (
            Some("code_exec"),
            VerifiedReset,
            &owner,
            Some("provider_in_flight"),
        ),
        (
            None,
            VerifiedReset,
            &wrong,
            Some("conversation_owner_mismatch"),
        ),
        (None, RequireIdle, &owner, Some("provider_in_flight")),
        (None, VerifiedReset, &owner, None),
    ] {
        assert_busy_retirement(
            &state,
            &host,
            &owner,
            (direct_tool, retirement, expected, error),
        )
        .await;
    }
}

async fn assert_busy_retirement(
    state: &AgentCliState,
    host: &FakeHost,
    owner: &dyna_accounts_contracts::NativeSessionOwner,
    (direct_tool, retirement, expected, error): (
        Option<&str>,
        crate::mcp::CliRetirement,
        &dyna_accounts_contracts::NativeSessionOwner,
        Option<&str>,
    ),
) {
    let registry = &state.mcp_registry;
    let (servers, pending) = crate::mcp_launch::prepare(
        state,
        host,
        &state.vendors[PROVIDER],
        (SID, direct_tool),
        "retirement-credential".into(),
    )
    .await
    .unwrap();
    let counter = Arc::clone(&pending.in_flight);
    pending.finish(owner.clone()).unwrap();
    counter.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        registry
            .retire_cli(SID, Some(expected), retirement)
            .err()
            .map(|error| error.code)
            .as_deref(),
        error,
    );
    assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 200);
    counter.fetch_sub(1, Ordering::SeqCst);
    registry
        .retire_cli(SID, Some(owner), crate::mcp::CliRetirement::VerifiedReset)
        .unwrap();
    assert_eq!(rpc(&servers[0], "ping", Value::Null).await.0, 401);
}

#[tokio::test]
async fn abandonment_write_failure_retires_the_bearer_and_prevents_live_reuse() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog::default());
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    selection(&host, None);
    run(&state, &host, 1).await.unwrap();
    let local = descriptor(&log, 0);
    assert_eq!(rpc(&local, "ping", Value::Null).await.0, 200);
    *host.fail_kv_put.lock().unwrap() = Some(format!("abandoned_native:{SID}"));
    assert_eq!(
        reset(&state, &host).await.unwrap_err().code,
        "storage_error"
    );
    assert_eq!(rpc(&local, "ping", Value::Null).await.0, 401);
    assert_eq!(
        run(&state, &host, 2).await.unwrap().error_code.as_deref(),
        Some("conversation_reset_required")
    );
    assert_eq!(rpc(&local, "ping", Value::Null).await.0, 401);
    assert_eq!(log.params_for("session/prompt").len(), 1);
    assert_eq!(log.params_for("session/new").len(), 1);
}

#[tokio::test]
async fn failed_cli_setup_drops_only_its_pending_credential() {
    let host = Arc::new(FakeHost::new());
    let log = Arc::new(FakeAcpLog {
        new_rpc_error: Some(json!({"code":-32000, "message":"failed setup"})),
        ..Default::default()
    });
    let mut state = state(&log);
    let _server = start_bridge(&mut state, &host).await;
    selection(&host, Some("code_exec"));
    assert!(run(&state, &host, 1).await.unwrap().error.is_some());
    let failed = descriptor(&log, 0);
    assert_eq!(rpc(&failed, "ping", Value::Null).await.0, 401);
    assert!(log.params_for("session/prompt").is_empty());
}

mod turnover;
