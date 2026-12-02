use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, AccountState, AccountSummary, REPORT_OUTCOME,
};
use sandbox_contracts::{METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL};
use serde_json::{Value, json};

use super::*;
use crate::accounts::{reconcile_missing_credentials, record_signin_completed};
use crate::agy::config::APP_DATA_DIR;
use crate::agy::login::TOKEN_FILE;
use crate::api;
use crate::manifest::{ACCOUNTS_SERVICE, TOOLS_SERVICE};
use crate::mcp::{self, McpRegistry, SessionMcpAuth};
use crate::vendor::SignInCompleted;

async fn post_mcp(url: &str, bearer: &str, body: Value) -> (u16, Value) {
    let http = wreq::Client::builder().build().unwrap();
    let resp = http
        .request(wreq::Method::POST, url)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let json = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
    (status, json)
}

fn make_mcp_auth(sandbox_service: Option<&str>) -> SessionMcpAuth {
    SessionMcpAuth {
        bearer: "secret123".to_owned(),
        sandbox_service: sandbox_service.map(str::to_owned),
        vendor: FakeVendor::arc("fake-agy", true),
        in_flight: Arc::new(AtomicUsize::new(0)),
    }
}

fn turn_req(sid: &str, provider: &str, model: &str) -> Value {
    json!({
        "session_id": sid,
        "prompt": "hi",
        "images": [],
        "model_config": { "provider": provider, "model": model },
        "max_steps": 12,
    })
}

#[tokio::test]
async fn mcp_sandbox_bearer_auth_and_roundtrip_for_remote_and_local_sessions() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_remote".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));
    registry.insert("s_local".to_owned(), make_mcp_auth(None));

    let remote_url = format!("http://{}/mcp/s_remote/sandbox", server.addr);
    let (status, unauth) = post_mcp(
        &remote_url,
        "wrong",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"], "unauthorized");

    let (_, list) = post_mcp(
        &remote_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read_file"]);

    let (_, remote_call) = post_mcp(
        &remote_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"x","toolSummary":"strip"}}}),
    )
    .await;
    let remote_text = remote_call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(remote_text.contains("sandbox:\"read_file\"") && !remote_text.contains("toolSummary"));
    assert!(!host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_INVOKE_TOOL).is_empty());

    let local_url = format!("http://{}/mcp/s_local/sandbox", server.addr);
    let (_, local_call) = post_mcp(
        &local_url,
        "secret123",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"y"}}}),
    )
    .await;
    assert!(local_call["result"]["content"][0]["text"].as_str().unwrap().contains("host:\"read_file\""));
    assert!(!host.calls_to(TOOLS_SERVICE, "invoke").is_empty());
}

#[tokio::test]
async fn mcp_sandbox_forwards_code_exec_js_arguments_intact() {
    let host = Arc::new(FakeHost::new());
    let registry = Arc::new(McpRegistry::default());
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    registry.insert("s_box".to_owned(), make_mcp_auth(Some(FAKE_SANDBOX_SERVICE)));

    let url = format!("http://{}/mcp/s_box/sandbox", server.addr);
    let (_, call) = post_mcp(
        &url,
        "secret123",
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "code_exec",
                "arguments": {
                    "code": "console.log(\"2\")",
                    "language": "js",
                    "description": "Print 2",
                    "toolSummary": "drop"
                }
            }
        }),
    )
    .await;
    assert_eq!(call["result"]["isError"], false);
    let invokes = host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_INVOKE_TOOL);
    let payload = invokes.last().unwrap();
    assert_eq!(payload["tool_name"], "code_exec");
    assert_eq!(payload["arguments"]["language"], "js");
    assert_eq!(payload["arguments"]["code"], "console.log(\"2\")");
    assert!(payload["arguments"].get("toolSummary").is_none());
}

#[tokio::test]
async fn sandbox_routing_respects_per_session_binding_and_invokes_sandbox_ensure() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("sandbox-route", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let _ = api::dispatch(
        &state,
        &host,
        "set_session_sandbox",
        json!({ "session_id": "s_remote", "runtime_id": "fake-sandbox" }),
    )
    .await
    .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", turn_req("s_remote", "fake-agy", "m"))
        .await
        .unwrap();
    assert_eq!(host.calls_to(FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_ENSURE).len(), 1);

    let status = api::dispatch(
        &state,
        &host,
        "compute_status",
        json!({ "session_id": "s_remote" }),
    )
    .await
    .unwrap();
    assert_eq!(status["state"], "awake");

    let local_status = api::dispatch(
        &state,
        &host,
        "compute_status",
        json!({ "session_id": "s_local" }),
    )
    .await
    .unwrap();
    assert_eq!(local_status["state"], "none");

    let _ = api::dispatch(&state, &host, "clear", json!({ "session_id": "s_remote" }))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "clear", json!({ "session_id": "s_local" }))
        .await
        .unwrap();
    let clears = host.calls_to(FAKE_SANDBOX_SERVICE, "clear");
    assert_eq!(clears.len(), 1);
    assert_eq!(clears[0]["session_id"], "s_remote");
}

#[tokio::test]
async fn usage_limit_reports_quota_refusal_and_switches() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    seed_account(&host, "acct_2", "fake-agy", false).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("QUOTA_RESET:1700003600".to_owned()));
    let state = test_state("switch", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_sw", "fake-agy", "m"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "account_switch");
    let reports = host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME);
    assert!(reports.iter().any(|r| {
        r["account_id"] == "acct_1" && r["outcome"]["kind"] == "quota_refusal"
    }));
}

#[tokio::test]
async fn restricted_error_quarantines_without_switching() {
    let host = FakeHost::new();
    seed_account(&host, "acct_1", "fake-agy", true).await;
    seed_account(&host, "acct_2", "fake-agy", false).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes
        .lock()
        .unwrap()
        .push_back(Err("RESTRICTED_403".to_owned()));
    let state = test_state("restrict", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let err = api::dispatch(&state, &host, "run_turn", turn_req("ses_q", "fake-agy", "m"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "account_restricted");
    let reports = host.calls_to(ACCOUNTS_SERVICE, REPORT_OUTCOME);
    assert!(reports.iter().any(|r| {
        r["account_id"] == "acct_1"
            && r["outcome"]["kind"] == "quarantine"
            && r["outcome"]["allow_switch"] == false
    }));
    assert_eq!(
        host.accounts.lock().unwrap().get("acct_1").unwrap().state,
        AccountState::Quarantined
    );
}

fn seed_with_state(host: &FakeHost, id: &str, provider: &str, state: AccountState) {
    host.accounts.lock().unwrap().insert(
        id.to_owned(),
        AccountSummary {
            id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: format!("Label {id}"),
            identity: String::new(),
            state,
            reason: None,
            created_at: 1,
            updated_at: 1,
        },
    );
}

fn write_cred_file(data_dir: &Path, provider: &str, id: &str) {
    let path = match provider {
        "antigravity" => data_dir
            .join(provider)
            .join("accounts")
            .join(id)
            .join(APP_DATA_DIR)
            .join(TOKEN_FILE),
        "mistral-vibe" => data_dir.join(provider).join("accounts").join(id).join(".env"),
        "claude-code" => data_dir
            .join(provider)
            .join("accounts")
            .join(id)
            .join(crate::claude::config::CREDENTIALS_FILE),
        other => panic!("unexpected provider {other}"),
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"cred").unwrap();
}

#[tokio::test]
async fn reconcile_marks_missing_credentials_expired_and_delete_credentials_removes_dir() {
    let host = FakeHost::new();
    let dir = temp_data_dir("reconcile-creds");
    for (provider, prefix) in [
        ("antigravity", "agy"),
        ("mistral-vibe", "vibe"),
        ("claude-code", "claude"),
    ] {
        let healthy = format!("{prefix}_ok");
        let missing = format!("{prefix}_missing");
        seed_with_state(&host, &healthy, provider, AccountState::Active);
        seed_with_state(&host, &missing, provider, AccountState::Active);
        write_cred_file(&dir, provider, &healthy);
    }
    let state = AgentCliState::new(
        dir.clone(),
        vec![
            Arc::new(crate::AgyVendor::new(dir.join("agy"), "dyna-agy-hook")),
            Arc::new(crate::VibeVendor::new(dir.join("vibe-acp"))),
            Arc::new(crate::ClaudeVendor::new(dir.join("claude"))),
        ],
    );

    reconcile_missing_credentials(&host, &state.vendors, &state.data_dir).await;
    for prefix in ["agy", "vibe", "claude"] {
        let accounts = host.accounts.lock().unwrap();
        assert_eq!(accounts[&format!("{prefix}_ok")].state, AccountState::Active);
        let missing = &accounts[&format!("{prefix}_missing")];
        assert_eq!(missing.state, AccountState::SignInExpired);
        assert_eq!(missing.reason.as_deref(), Some("Sign-in missing"));
    }

    let _ = api::dispatch(
        &state,
        &host,
        ACCOUNT_DELETE_CREDENTIALS,
        json!({ "account_id": "agy_ok" }),
    )
    .await
    .unwrap();
    assert!(!dir.join("antigravity").join("accounts").join("agy_ok").exists());
}

async fn finish_signin(
    host: &FakeHost,
    id: &str,
    provider: &str,
    default_prefix: &str,
    label: Option<&str>,
) {
    record_signin_completed(
        host,
        &SignInCompleted {
            account_id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: label.map(str::to_owned),
            identity: String::new(),
        },
        default_prefix,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn signin_generates_numbered_default_labels_and_reuses_lowest_gap() {
    let host = FakeHost::new();
    for (provider, prefix, expected) in [
        ("antigravity", "agy", "Antigravity"),
        ("mistral-vibe", "vibe", "Mistral Vibe"),
        ("claude-code", "claude", "Claude Code"),
    ] {
        let (id1, id2, id3) = (
            format!("{prefix}_aaa111"),
            format!("{prefix}_bbb222"),
            format!("{prefix}_ccc333"),
        );
        finish_signin(&host, &id1, provider, expected, None).await;
        finish_signin(&host, &id2, provider, expected, Some("   ")).await;
        assert_eq!(host.accounts.lock().unwrap()[&id1].label, format!("{expected} 1"));
        assert_eq!(host.accounts.lock().unwrap()[&id2].label, format!("{expected} 2"));

        host.accounts.lock().unwrap().remove(&id1);
        finish_signin(&host, &id3, provider, expected, None).await;
        finish_signin(&host, &id2, provider, expected, None).await;
        assert_eq!(host.accounts.lock().unwrap()[&id3].label, format!("{expected} 1"));
        assert_eq!(host.accounts.lock().unwrap()[&id2].label, format!("{expected} 2"));
    }
}
