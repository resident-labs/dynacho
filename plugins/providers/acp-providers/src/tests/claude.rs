use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{
    AccountState, PendingSignIn, SIGNIN_CANCEL, SIGNIN_FINISH, SIGNIN_START, SignInFinishRes,
    SignInStep,
};
use nacho_contracts::agent::{ClearRes, ExternalTurnRes, SteerRes};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use super::*;
use crate::api;
use crate::claude::ClaudeVendor;
use crate::claude::config::{
    CLAUDE_STATE_FILE, CREDENTIALS_FILE, MCP_CONFIG_FILE, SYSTEM_PROMPT_FILE, build_clean_env,
    cleanup_session_files, extract_session_id_from_args,
};
use crate::claude::errors::classify_text;
use crate::claude::login::{extract_auth_url, validate_paste};
use crate::claude::stream::{ClaudeStreamClient, can_use_tool_decision};
use crate::client::SessionClient;
use crate::installer::{CLAUDE_CHECK_ARGS, InstallSpec};
use crate::vendor::{LaunchContext, TurnErrorKind, VendorTransport};

mod account_switch;
mod auth_expiry;

#[derive(Default)]
struct FakeClaudeLog {
    spawn_args: Mutex<Vec<Vec<String>>>,
    control_requests: Mutex<Vec<Value>>,
    user_messages: Mutex<Vec<Value>>,
    fail_resume_init: Mutex<bool>,
    outcomes: Mutex<VecDeque<Vec<Value>>>,
}

fn fake_claude_factory(log: Arc<FakeClaudeLog>) -> ClientFactory {
    Arc::new(move |transport, spec, _cwd| {
        assert_eq!(transport, VendorTransport::ClaudeStream);
        log.spawn_args.lock().unwrap().push(spec.args.clone());
        let sid = extract_session_id_from_args(&spec.args).unwrap_or_else(|| "sid_1".to_owned());
        let is_resume = spec.args.iter().any(|a| a == "--resume");
        let (client_read, server_write) = tokio::io::duplex(65_536);
        let (server_read, client_write) = tokio::io::duplex(65_536);
        let log = Arc::clone(&log);
        tokio::spawn(run_fake_claude(server_read, server_write, log, is_resume));
        Ok(SessionClient::Claude(ClaudeStreamClient::from_io(
            client_read,
            client_write,
            sid,
        )))
    })
}

async fn run_fake_claude(
    reader: tokio::io::DuplexStream,
    mut writer: tokio::io::DuplexStream,
    log: Arc<FakeClaudeLog>,
    is_resume: bool,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match msg.get("type").and_then(Value::as_str).unwrap_or_default() {
            "control_request" => {
                if !handle_fake_control(&mut writer, &log, is_resume, &msg).await {
                    return;
                }
            }
            "user" => handle_fake_user(&mut writer, &log, msg).await,
            _ => {}
        }
    }
}

async fn handle_fake_control(
    writer: &mut tokio::io::DuplexStream,
    log: &FakeClaudeLog,
    is_resume: bool,
    msg: &Value,
) -> bool {
    let req_id = msg["request_id"].as_str().unwrap_or_default().to_owned();
    let req = msg.get("request").cloned().unwrap_or(Value::Null);
    let subtype = req["subtype"].as_str().unwrap_or_default().to_owned();
    log.control_requests.lock().unwrap().push(req);
    if subtype == "initialize" && is_resume && *log.fail_resume_init.lock().unwrap() {
        *log.fail_resume_init.lock().unwrap() = false;
        send_json(
            writer,
            json!({
                "type": "control_response",
                "response": { "subtype": "error", "request_id": req_id, "error": "session not found" }
            }),
        )
        .await;
        return false;
    }
    if subtype != "interrupt" {
        send_json(
            writer,
            json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": req_id, "response": {} }
            }),
        )
        .await;
    }
    true
}

async fn handle_fake_user(
    writer: &mut tokio::io::DuplexStream,
    log: &FakeClaudeLog,
    msg: Value,
) {
    log.user_messages.lock().unwrap().push(msg);
    let frames = log
        .outcomes
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| {
            vec![json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "result": "ok",
                "usage": {
                    "input_tokens": 10,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 5
                }
            })]
        });
    for frame in frames {
        send_json(writer, frame).await;
    }
}

fn claude_turn_input(sid: &str, model: &str, prompt: &str) -> Value {
    let resolved = match model {
        "sonnet" => "claude-sonnet-4-6",
        "opus" => "claude-opus-4-6",
        other => other,
    };
    json!({
        "session_id": sid,
        "turn_id": 1,
        "prompt": prompt,
        "images": [],
        "model_config": { "provider": "claude-code", "model": resolved },
    })
}

fn claude_test_state(tag: &str, log: Arc<FakeClaudeLog>) -> (AgentCliState, PathBuf) {
    let dir = temp_data_dir(tag);
    let vendor: Arc<dyn AcpVendor> = Arc::new(ClaudeVendor::new(dir.join("claude")));
    let mut state =
        AgentCliState::new(dir.clone(), vec![vendor], crate::tests::test_process_runtime());
    state.cancel_timeout = Duration::from_millis(80);
    state.client_factory = Some(fake_claude_factory(log));
    (state, dir)
}

fn streamed_turn_frames() -> Vec<Value> {
    vec![
        json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "msg_1" } } }),
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "plan" } } }),
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "hello " } } }),
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "world" } } }),
        json!({
            "type": "assistant",
            "message": {
                "id": "msg_1",
                "content": [
                    { "type": "thinking", "thinking": "plan" },
                    { "type": "text", "text": "hello world" },
                    { "type": "tool_use", "id": "tu_1", "name": "mcp__box__read_file", "input": { "path": "a.rs" } }
                ]
            }
        }),
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "tu_1", "content": "file data", "is_error": false }]
            }
        }),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "hello world",
            "usage": {
                "input_tokens": 100,
                "cache_creation_input_tokens": 40,
                "cache_read_input_tokens": 50,
                "output_tokens": 20
            }
        }),
    ]
}

fn write_mock_claude_script(dir: &std::path::Path) -> PathBuf {
    let script = dir.join("fake-claude");
    fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "2.1.300 (Claude Code)"
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "login" ]; then
  echo "Visit https://claude.ai/oauth/authorize?client_id=test&state=s123"
  read code
  if [ "$code" = "valid_code#s123" ]; then
    printf '{"claudeAiOauth":{"accessToken":"tok"}}' > "$CLAUDE_CONFIG_DIR/.credentials.json"
    printf '{"oauthAccount":{"emailAddress":"aria@example.test"}}' > "$CLAUDE_CONFIG_DIR/.claude.json"
    exit 0
  fi
  exit 1
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn claude_config_prepares_flags_and_private_session_files() {
    let dir = temp_data_dir("claude-cfg");
    let acct_dir = dir.join("claude-code").join("accounts").join("acct_1");
    let session_dir = dir.join("sessions").join("ses_1");
    let cwd = session_dir.join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let vendor = ClaudeVendor::new(PathBuf::from("/usr/local/bin/claude"));
    let mcp = vec![json!({
        "name": "box",
        "type": "http",
        "url": "http://127.0.0.1:4444/mcp/ses_1/box",
        "headers": [{ "name": "Authorization", "value": "Bearer tok123" }]
    })];
    let spec = vendor
        .prepare_launch(&LaunchContext {
            account_dir: &acct_dir,
            session_cwd: &cwd,
            session_id: "ses_1",
            model: "claude-sonnet-4-6",
            system_prompt: "room rules here",
            mcp_servers: &mcp,
            resume_session_id: None,
            direct_tool: None,
        })
        .unwrap();

    assert!(spec.clear_env);
    assert!(spec.args.windows(2).any(|w| w == ["--tools", ""]));
    assert!(spec.args.windows(2).any(|w| w == ["--setting-sources", ""]));
    assert!(spec.args.iter().any(|a| a == "--disable-slash-commands"));
    assert!(spec.args.windows(2).any(|w| w == ["--model", "claude-sonnet-4-6"]));
    assert!(spec.args.iter().any(|a| a == "--session-id"));
    assert!(spec.args.iter().any(|a| a == "--mcp-config"));
    assert!(spec.args.iter().any(|a| a == "--system-prompt-file"));

    let mcp_path = session_dir.join(MCP_CONFIG_FILE);
    let prompt_path = session_dir.join(SYSTEM_PROMPT_FILE);
    assert_eq!(fs::metadata(&mcp_path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(&prompt_path).unwrap().permissions().mode() & 0o777, 0o600);
    let mcp_json: Value = serde_json::from_slice(&fs::read(&mcp_path).unwrap()).unwrap();
    assert_eq!(mcp_json["mcpServers"]["box"]["headers"]["Authorization"], "Bearer tok123");
    assert_eq!(fs::read_to_string(&prompt_path).unwrap(), "room rules here");

    cleanup_session_files(&session_dir);
    assert!(!mcp_path.exists());
    assert!(!prompt_path.exists());
}

#[test]
fn claude_clean_env_strips_host_session_and_credential_vars() {
    let dir = temp_data_dir("claude-env");
    let acct_dir = dir.join("acct");
    let base_env = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("CLAUDECODE".to_owned(), "1".to_owned()),
        ("CLAUDE_CODE_SESSION_ID".to_owned(), "host_sid".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-leak".to_owned()),
        ("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), "sk-ant-oat-leak".to_owned()),
        ("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy".to_owned()),
        ("DISPLAY".to_owned(), ":0".to_owned()),
    ];
    let clean = build_clean_env(&base_env, &acct_dir, &dir.join("tmp"), true);
    let keys: Vec<&str> = clean.iter().map(|(k, _)| k.as_str()).collect();
    for forbidden in [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ELECTRON_RUN_AS_NODE",
        "HTTPS_PROXY",
        "DISPLAY",
    ] {
        assert!(!keys.contains(&forbidden), "leaked env var {forbidden}");
    }
    assert!(clean.iter().any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == &acct_dir.to_string_lossy()));
    assert!(clean.iter().any(|(k, v)| k == "DISABLE_TELEMETRY" && v == "1"));
    assert!(clean.iter().any(|(k, v)| k == "DISABLE_AUTOUPDATER" && v == "1"));
}

#[tokio::test]
async fn claude_stream_projects_events_and_switches_model() {
    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;

    let log = Arc::new(FakeClaudeLog::default());
    log.outcomes.lock().unwrap().push_back(streamed_turn_frames());
    let (state, _dir) = claude_test_state("claude-turn", Arc::clone(&log));

    let mut req = claude_turn_input("ses_c1", "sonnet", "say hi");
    req["system_prompt"] = json!("dyna composed prompt");
    let res: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res.answer, "");
    assert_eq!(log.user_messages.lock().unwrap()[0]["message"]["content"], "say hi");

    let events = host.session_events.lock().unwrap().clone();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["assistant_message", "tool_call", "tool_result"]);
    assert_eq!(events[0]["payload"]["content"], "hello world");
    assert!(!state.supervisor.turn_status("ses_c1").running);
    assert!(log.control_requests.lock().unwrap().iter().all(|r| r["subtype"] != "set_model"));

    let _ = api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_c1", "opus", "switch"))
        .await
        .unwrap();
    let set_models: Vec<String> = log
        .control_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["subtype"] == "set_model")
        .map(|r| r["model"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(set_models, ["claude-opus-4-6"]);
}

#[tokio::test]
async fn claude_steer_and_cancel_send_user_and_interrupt() {
    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;
    let log = Arc::new(FakeClaudeLog::default());
    let (state, _dir) = claude_test_state("claude-sc", Arc::clone(&log));

    let _ = api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_s", "sonnet", "t1"))
        .await
        .unwrap();
    let guard = state.supervisor.get("ses_s").unwrap().enter_prompt();
    let steer: SteerRes = decode(
        api::dispatch(&state, &host, "steer", json!({ "session_id": "ses_s", "content": "pivot" }))
            .await
            .unwrap(),
    )
    .unwrap();
    drop(guard);
    assert_eq!(steer.queued, 1);

    let _ = api::dispatch(&state, &host, "cancel_turn", json!({ "session_id": "ses_s" }))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(log.control_requests.lock().unwrap().iter().any(|r| r["subtype"] == "interrupt"));
}

#[tokio::test]
async fn claude_resume_failure_keeps_the_handle_without_prompt_and_clear_removes_files() {
    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;
    let log = Arc::new(FakeClaudeLog::default());
    let (state, dir) = claude_test_state("claude-res", Arc::clone(&log));

    let _ = api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_r", "sonnet", "t1"))
        .await
        .unwrap();
    let sid_1 = crate::supervisor::persisted_acp_session(&host, "ses_r")
        .await
        .unwrap()
        .unwrap()
        .acp_session_id;

    let _ = state.supervisor.reap_idle(Duration::ZERO).await;
    *log.fail_resume_init.lock().unwrap() = true;
    let err = api::dispatch(
        &state,
        &host,
        "run_external_turn",
        claude_turn_input("ses_r", "sonnet", "t2"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "claude_control");

    let spawns = log.spawn_args.lock().unwrap().clone();
    assert_eq!(spawns.len(), 2);
    assert!(
        spawns[1]
            .windows(2)
            .any(|w| w == ["--resume", sid_1.as_str()])
    );
    assert_eq!(log.user_messages.lock().unwrap().len(), 1);
    let sid_2 = crate::supervisor::persisted_acp_session(&host, "ses_r")
        .await
        .unwrap()
        .unwrap()
        .acp_session_id;
    assert_eq!(sid_1, sid_2);

    let session_dir = dir.join("sessions").join("ses_r");
    assert!(session_dir.join(MCP_CONFIG_FILE).is_file());
    assert!(session_dir.join(SYSTEM_PROMPT_FILE).is_file());

    let cleared: ClearRes = decode(
        api::dispatch(&state, &host, "clear", json!({ "session_id": "ses_r" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cleared.cleared);
    assert!(!session_dir.join(MCP_CONFIG_FILE).exists());
    assert!(!session_dir.join(SYSTEM_PROMPT_FILE).exists());
}

#[tokio::test]
async fn claude_can_use_tool_gate_and_unknown_control_reply() {
    let allowed = vec!["sandbox".to_owned(), "github".to_owned()];
    let allow_sandbox = can_use_tool_decision(
        &json!({ "subtype": "can_use_tool", "tool_name": "mcp__sandbox__read_file", "input": { "path": "a.rs" } }),
        &allowed,
        None,
    );
    assert_eq!(allow_sandbox["behavior"], "allow");
    assert_eq!(allow_sandbox["updatedInput"]["path"], "a.rs");

    let allow_github = can_use_tool_decision(
        &json!({ "subtype": "can_use_tool", "tool_name": "mcp__github__list_issues", "input": {} }),
        &allowed,
        None,
    );
    assert_eq!(allow_github["behavior"], "allow");

    for denied in ["Bash", "Read", "Edit", "Agent", "mcp__dyna__post", "mcp__other__tool"] {
        let decision = can_use_tool_decision(
            &json!({ "subtype": "can_use_tool", "tool_name": denied, "input": {} }),
            &allowed,
            None,
        );
        assert_eq!(decision["behavior"], "deny", "expected deny for {denied}");
    }

    let (client_read, mut server_write) = tokio::io::duplex(4096);
    let (server_read, client_write) = tokio::io::duplex(4096);
    let _client = ClaudeStreamClient::from_io(client_read, client_write, "s1".to_owned());
    let mut lines = BufReader::new(server_read).lines();

    send_json(
        &mut server_write,
        json!({
            "type": "control_request",
            "request_id": "in_1",
            "request": { "subtype": "unknown_future_hook" }
        }),
    )
    .await;
    let reply_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_str(&reply_line).unwrap();
    assert_eq!(reply["type"], "control_response");
    assert_eq!(reply["response"]["subtype"], "error");
    assert_eq!(reply["response"]["request_id"], "in_1");
}

#[tokio::test]
async fn claude_errors_and_rate_limit_trigger_account_switch() {
    let now = 1_700_000_000;
    assert!(matches!(
        classify_text("status:429 rate_limit_error resets_at:1700003600", now),
        TurnErrorKind::UsageLimit { reset_at: Some(1_700_003_600), .. }
    ));
    assert!(matches!(
        classify_text("API Error: 503 [429]: rate_limit_error (reset after 1h 30m)", now),
        TurnErrorKind::UsageLimit { reset_at: Some(1_700_005_400), .. }
    ));
    assert!(matches!(
        classify_text("API Error: 529 overloaded_error", now),
        TurnErrorKind::Transient { .. }
    ));
    assert!(matches!(
        classify_text("status:403 organization_disabled", now),
        TurnErrorKind::Restricted { .. }
    ));
    match classify_text("status:401 authentication_failed api_key=sk-ant-secret1234567890", now) {
        TurnErrorKind::Other { message } => {
            assert!(!message.contains("sk-ant-secret1234567890"));
        }
        other => panic!("expected Other, got {other:?}"),
    }

    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;
    seed_account(&host, "c2", "claude-code", false).await;
    let log = Arc::new(FakeClaudeLog::default());
    log.outcomes.lock().unwrap().push_back(vec![
        json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "status": "rejected", "resetsAt": 1_700_003_600 }
        }),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "api_error_status": 429,
            "result": "Rate limit reached"
        }),
    ]);
    let (state, _dir) = claude_test_state("claude-rl", Arc::clone(&log));
    let err = api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_rl", "sonnet", "hi"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "rate_limited");
}

#[tokio::test]
async fn claude_login_mock_cli_oauth_flow_and_cancel() {
    assert_eq!(
        extract_auth_url("Open https://claude.ai/oauth/authorize?state=xyz to sign in"),
        Some("https://claude.ai/oauth/authorize?state=xyz".to_owned())
    );
    assert!(extract_auth_url("https://evil.example/oauth?state=xyz").is_none());
    assert_eq!(validate_paste("  abc123#state_456  "), Some("abc123#state_456".to_owned()));
    assert!(validate_paste("bad code with spaces").is_none());

    let dir = temp_data_dir("claude-login");
    let script = write_mock_claude_script(&dir);
    let host = FakeHost::new();
    let vendor: Arc<dyn AcpVendor> = Arc::new(ClaudeVendor::new(script));
    let state = AgentCliState::new(dir.clone(), vec![Arc::clone(&vendor)], crate::tests::test_process_runtime());

    let started: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "claude-code" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(started.step, SignInStep::OAuthLink { .. }));

    let finished: SignInFinishRes = decode(
        api::dispatch(
            &state,
            &host,
            SIGNIN_FINISH,
            json!({
                "attempt_id": started.attempt_id,
                "input": "valid_code#s123",
                "label": "Personal Claude"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let acct = host.accounts.lock().unwrap()[&finished.account_id].clone();
    assert_eq!(acct.provider_id, "claude-code");
    assert_eq!(acct.label, "Personal Claude");
    assert_eq!(acct.identity, "aria@example.test");
    assert_eq!(acct.state, AccountState::Active);
    let acct_dir = dir.join("claude-code").join("accounts").join(&finished.account_id);
    assert!(!vendor.credentials_missing(&acct_dir));
    assert!(acct_dir.join(CREDENTIALS_FILE).is_file());
    assert!(acct_dir.join(CLAUDE_STATE_FILE).is_file());

    let started2: PendingSignIn = decode(
        api::dispatch(
            &state,
            &host,
            SIGNIN_START,
            json!({ "provider_id": "claude-code", "reconnect_account_id": finished.account_id }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = api::dispatch(&state, &host, SIGNIN_CANCEL, json!({ "attempt_id": started2.attempt_id }))
        .await
        .unwrap();
    assert!(vendor.pending_signin().is_none());
}

#[tokio::test]
async fn claude_missing_binary_runs_installer_and_transitions_to_oauth() {
    let dir = temp_data_dir("claude-install");
    let script = write_mock_claude_script(&dir);
    let host = FakeHost::new();
    let missing_bin = dir.join("install-target").join("claude");
    let install_spec = InstallSpec {
        program: "sh".to_owned(),
        args: vec![
            "-c".to_owned(),
            format!(
                "cp '{}' '{}' && chmod 755 '{}'",
                script.display(),
                missing_bin.display(),
                missing_bin.display()
            ),
        ],
        env: Vec::new(),
        remove_existing: false,
    };
    let vendor: Arc<dyn AcpVendor> =
        Arc::new(ClaudeVendor::new(missing_bin).with_install_spec(install_spec));
    let state = AgentCliState::new(
        dir,
        vec![Arc::clone(&vendor)],
        crate::tests::test_process_runtime(),
    );

    let installing: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "claude-code" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(installing.step, SignInStep::Installing { .. }));
    assert_eq!(CLAUDE_CHECK_ARGS, &["--version"]);

    let mut reached_oauth = false;
    for _ in 0..80 {
        if let Some(p) = vendor.pending_signin()
            && matches!(p.step, SignInStep::OAuthLink { .. })
        {
            reached_oauth = true;
            let _ = api::dispatch(&state, &host, SIGNIN_CANCEL, json!({ "attempt_id": p.attempt_id }))
                .await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(reached_oauth, "installer should transition into OAuthLink");
}

#[tokio::test]
async fn claude_ignores_allowed_rate_limit_and_keeps_unstreamed_text_after_thinking() {
    let host = FakeHost::new();
    seed_account(&host, "c1", "claude-code", true).await;
    seed_account(&host, "c2", "claude-code", false).await;
    let log = Arc::new(FakeClaudeLog::default());
    log.outcomes.lock().unwrap().push_back(vec![
        json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "m_mix" } } }),
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "thought" } } }),
        json!({
            "type": "assistant",
            "message": {
                "id": "m_mix",
                "content": [
                    { "type": "thinking", "thinking": "thought" },
                    { "type": "text", "text": "final answer" }
                ]
            }
        }),
        json!({ "type": "result", "subtype": "success", "is_error": false, "result": "final answer" }),
    ]);
    log.outcomes.lock().unwrap().push_back(vec![
        json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "allowed", "resetsAt": 1_700_003_600 } }),
        json!({ "type": "result", "subtype": "error_during_execution", "is_error": true, "result": "bad request" }),
    ]);
    let (state, _dir) = claude_test_state("claude-mix", Arc::clone(&log));

    let ok: ExternalTurnRes = decode(
        api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_mix", "sonnet", "go"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ok.answer, "final answer");

    let err = api::dispatch(&state, &host, "run_external_turn", claude_turn_input("ses_mix", "sonnet", "fail"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "acp_turn_failed");
}

#[test]
fn claude_code_uses_the_anthropic_svg_icon() {
    let vendor = crate::claude::ClaudeVendor::new(PathBuf::from("claude"));
    let provider = vendor.provider();
    assert!(provider.icon.starts_with("<svg "), "{}", provider.icon);
    assert!(provider.icon.contains(r#"viewBox="0 0 24 24""#), "{}", provider.icon);
    assert!(provider.icon.contains("currentColor"), "{}", provider.icon);
    assert!(provider.icon.contains("M14.2 4h2.5L22 20h-2.6L14.2 4Z"), "{}", provider.icon);
    assert!(
        provider
            .capabilities
            .contains(&dyna_accounts_contracts::ProviderCapability::Preferred)
    );
    assert!(
        provider
            .capabilities
            .contains(&dyna_accounts_contracts::ProviderCapability::CliCodemodeOnly)
    );
    assert!(
        !provider
            .capabilities
            .contains(&dyna_accounts_contracts::ProviderCapability::QuotaHandoff)
    );
}

#[test]
fn claude_narrow_env_overrides_inherited_claudeai_mcp_servers_while_ordinary_keeps_it() {
    let dir = temp_data_dir("claude-narrow-env");
    let acct_dir = dir.join("acct");
    let base_env = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "true".to_owned()),
        ("enable_claudeai_mcp_servers".to_owned(), "1".to_owned()),
    ];
    let ordinary = build_clean_env(&base_env, &acct_dir, &dir.join("tmp"), false);
    assert!(
        ordinary
            .iter()
            .any(|(k, v)| k == "ENABLE_CLAUDEAI_MCP_SERVERS" && v == "true")
    );
    let mut narrow = ordinary;
    crate::claude::config::apply_narrow_env(&mut narrow);
    assert_eq!(
        narrow
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("ENABLE_CLAUDEAI_MCP_SERVERS"))
            .collect::<Vec<_>>(),
        vec![&("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "false".to_owned())]
    );
}

#[tokio::test]
async fn claude_api_check_narrow_ready_fails_closed_on_managed_mcp_conflict() {
    let dir = temp_data_dir("claude-narrow-ready");
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let check_flag = Arc::clone(&flag);
    let vendor: Arc<dyn AcpVendor> = Arc::new(
        ClaudeVendor::new(dir.join("claude"))
            .with_managed_mcp_check(Arc::new(move || {
                check_flag.load(std::sync::atomic::Ordering::SeqCst)
            })),
    );
    let state = AgentCliState::new(
        dir,
        vec![vendor],
        Arc::new(agent_cli_host::AgentCliHost::new()),
    );
    let host = FakeHost::new();

    let ok = api::dispatch(
        &state,
        &host,
        dyna_accounts_contracts::CHECK_NARROW_READY,
        json!({ "provider_id": "claude-code" }),
    )
    .await
    .unwrap();
    assert_eq!(ok, Value::Null);

    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = api::dispatch(
        &state,
        &host,
        dyna_accounts_contracts::CHECK_NARROW_READY,
        json!({ "provider_id": "claude-code" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "claude_managed_mcp_conflict");
}

#[test]
fn claude_stream_init_tools_rejects_malformed_or_mixed_arrays() {
    let valid = json!({
        "type": "system",
        "subtype": "init",
        "session_id": "s_narrow_init",
        "claude_code_version": "2.1.42",
        "tools": ["mcp__sandbox__code_exec"],
    });
    assert_eq!(
        crate::claude::stream::parse_init_tools(&valid),
        Some(vec!["mcp__sandbox__code_exec"])
    );
    for malformed in [
        json!({ "type": "system", "subtype": "init" }),
        json!({ "type": "system", "subtype": "init", "tools": "mcp__sandbox__code_exec" }),
        json!({ "type": "system", "subtype": "init", "tools": ["mcp__sandbox__code_exec", 42] }),
        json!({ "type": "system", "subtype": "init", "tools": ["mcp__sandbox__code_exec", null] }),
    ] {
        assert_eq!(
            crate::claude::stream::parse_init_tools(&malformed),
            None,
            "malformed tools must not parse as a valid list: {malformed}"
        );
    }
}

#[tokio::test]
async fn claude_stream_handles_system_init_and_narrow_can_use_tool() {
    let (client_read, mut server_write) = tokio::io::duplex(4096);
    let (server_read, client_write) = tokio::io::duplex(4096);
    let client = ClaudeStreamClient::from_stream(
        client_read,
        client_write,
        "s_narrow_init".to_owned(),
        None,
        (vec!["sandbox".to_owned()], Some("code_exec".to_owned())),
    );
    let mut lines = BufReader::new(server_read).lines();

    let init_frame = json!({
        "type": "system",
        "subtype": "init",
        "session_id": "s_narrow_init",
        "claude_code_version": "2.1.42",
        "tools": ["mcp__sandbox__code_exec"],
        "mcp_servers": [{ "name": "sandbox", "token": "secret-not-logged" }]
    });
    server_write
        .write_all(format!("{init_frame}\n").as_bytes())
        .await
        .unwrap();

    for (req_id, tool_name, expected) in [
        ("r_allow", "mcp__sandbox__code_exec", "allow"),
        ("r_deny_other_sandbox", "mcp__sandbox__read_file", "deny"),
        ("r_deny_builtin", "Bash", "deny"),
    ] {
        let req = json!({
            "type": "control_request",
            "request_id": req_id,
            "request": { "subtype": "can_use_tool", "tool_name": tool_name, "input": {} }
        });
        server_write
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["response"]["request_id"], req_id);
        assert_eq!(reply["response"]["response"]["behavior"], expected, "{tool_name}: {reply}");
    }

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let prompt_fut = client
        .submit_prompt(crate::acp::PromptInput { text: "hi", images: &[] }, tx)
        .await
        .unwrap();
    let sent: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(sent["type"], "user");
    let done = json!({ "type": "result", "subtype": "success", "is_error": false, "result": "ok" });
    server_write
        .write_all(format!("{done}\n").as_bytes())
        .await
        .unwrap();
    assert_eq!(prompt_fut.await.unwrap()["result"], "ok");
}
