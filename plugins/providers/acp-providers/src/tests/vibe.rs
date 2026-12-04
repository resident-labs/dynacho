use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountState, PendingSignIn, SIGNIN_FINISH, SIGNIN_PENDING, SIGNIN_START, SignInFinishRes,
    SignInPendingRes, SignInStep,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::api;
use crate::vibe::VibeVendor;
use crate::vibe::binary::{
    VIBE_VERSION, release_url, validate_release_url, verify_archive_file, verify_sha256,
};
use crate::vibe::config::{
    DISABLED_TOOLS, DYNA_AGENT_INSTRUCTIONS, build_clean_env, session_agent_name,
    write_account_config, write_session_agent,
};
use crate::vibe::login::{
    read_whoami_email, validate_complete_response, validate_reconnect_id, validate_signin_url,
};

#[test]
fn vibe_config_writes_explicit_disabled_tools_agent_toml_and_isolated_env() {
    let dir = temp_data_dir("vibe-cfg");
    let tmp = dir.join("tmp");
    let servers = vec!["sandbox".to_owned(), "dyna".to_owned()];
    write_account_config(&dir, &servers).unwrap();

    let cfg = fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(!cfg.contains("disabled_tools = [\"*\"]"));
    for line in [
        "default_approval_policy = \"auto-approve\"",
        "default_agent = \"dyna\"",
        "enable_update_checks = false",
        "enable_auto_update = false",
        "enable_notifications = false",
        "include_project_context = false",
        "outside_workdir = \"deny\"",
        "auto_worktree = false",
        "enabled_agents = [\"dyna\", \"dyna-*\"]",
        "disabled_skills = [\"*\"]",
        "experimental_enable_registry_skills = false",
        "disabled_plugins = [\"*\"]",
        "experimental_enable_remote_plugins = false",
        "experimental_enable_document_library_connector = false",
        "experimental_enable_mistral_mcp_connector = false",
    ] {
        assert!(cfg.contains(line), "missing {line}");
    }
    for tool in DISABLED_TOOLS {
        assert!(cfg.contains(&format!("\"{tool}\"")), "missing {tool}");
    }

    let agent = fs::read_to_string(dir.join("agents/dyna.toml")).unwrap();
    assert!(agent.contains(DYNA_AGENT_INSTRUCTIONS));

    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("MISTRAL_API_KEY".to_owned(), "secret-key".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy:8080".to_owned()),
    ];
    let env = build_clean_env(&base, &dir, &tmp);
    assert!(!env.iter().any(|(k, _)| matches!(k.as_str(), "MISTRAL_API_KEY" | "HTTPS_PROXY")));
    let vibe_home = env.iter().find(|(k, _)| k == "VIBE_HOME").unwrap().1.clone();
    let home = env.iter().find(|(k, _)| k == "HOME").unwrap().1.clone();
    assert_eq!(vibe_home, home);
    assert!(env.iter().any(|(k, v)| k == "VIBE_TEST_DISABLE_KEYRING" && v == "1"));
}

#[test]
fn vibe_config_writes_enabled_tools_allowlist_for_configured_mcp_servers() {
    let dir = temp_data_dir("vibe-allowlist");
    let servers = vec!["sandbox".to_owned(), "dyna".to_owned()];
    write_account_config(&dir, &servers).unwrap();

    let cfg = fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(cfg.contains("enabled_tools = [\"mcp_*\", \"sandbox_*\", \"dyna_*\"]"));

    let agent = fs::read_to_string(dir.join("agents/dyna.toml")).unwrap();
    assert!(agent.contains("enabled_tools = [\"mcp_*\", \"sandbox_*\", \"dyna_*\"]"));

    let session_agent = write_session_agent(&dir, "s_1", "Room prompt", &servers).unwrap();
    let session_toml =
        fs::read_to_string(dir.join(format!("agents/{session_agent}.toml"))).unwrap();
    assert!(session_toml.contains("Room prompt"));
    assert!(session_toml.contains("enabled_tools = [\"mcp_*\", \"sandbox_*\", \"dyna_*\"]"));
}

#[test]
fn vibe_login_validates_reconnect_id_and_signin_url() {
    assert_eq!(validate_reconnect_id(Some("vibe_123")).unwrap().as_deref(), Some("vibe_123"));
    assert!(validate_reconnect_id(Some("../escape")).is_err());
    assert!(validate_reconnect_id(Some("a/b")).is_err());

    assert!(validate_signin_url("https://console.mistral.ai/auth?code=1").is_ok());
    assert!(validate_signin_url("https://evil.example/auth").is_err());
    assert!(validate_signin_url("https://console.mistral.ai@evil.example/auth").is_err());
}

fn write_fake_vibe_login_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake-vibe-acp.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo 'vibe-acp 3.1.5'; exit 0; fi\n\
         read line1 || exit 1\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}'\n\
         read line2 || exit 1\n\
         [ -n \"$VIBE_HOME\" ] || exit 1\n\
         printf '%s' \"$line2\" > \"$VIBE_HOME/req_start.json\"\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"attemptId\":\"att_v1\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=1\"}}}}'\n\
         read line3 || exit 1\n\
         printf '%s' \"$line3\" > \"$VIBE_HOME/req_complete.json\"\n\
         printf 'MISTRAL_API_KEY=tok\\n' > \"$VIBE_HOME/.env\"\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"status\":\"completed\",\"persistResult\":\"completed\"}}}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

#[tokio::test]
async fn vibe_browser_auth_delegated_start_and_complete_flow() {
    let dir = temp_data_dir("vibe-login");
    let script = write_fake_vibe_login_script(&dir);
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(script));
    let state = AgentCliState::new(dir.clone(), vec![vendor], crate::tests::test_process_runtime());
    let host = FakeHost::new();

    let started: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "mistral-vibe" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(started.attempt_id, "att_v1");
    assert!(matches!(started.step, SignInStep::BrowserPoll { .. }));

    let pending: SignInPendingRes = decode(
        api::dispatch(&state, &host, SIGNIN_PENDING, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert!(pending.pending.is_some());

    let finished: SignInFinishRes = decode(
        api::dispatch(
            &state,
            &host,
            SIGNIN_FINISH,
            json!({ "attempt_id": "att_v1", "input": "", "label": "Pro" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(finished.account_id.starts_with("vibe_"));
    let acct_dir = dir
        .join("mistral-vibe/accounts")
        .join(&finished.account_id);
    let start_rpc: Value =
        serde_json::from_slice(&fs::read(acct_dir.join("req_start.json")).unwrap()).unwrap();
    let complete_rpc: Value =
        serde_json::from_slice(&fs::read(acct_dir.join("req_complete.json")).unwrap()).unwrap();
    assert_eq!(start_rpc["params"]["_meta"], json!({ "action": "start" }));
    assert_eq!(
        complete_rpc["params"]["_meta"],
        json!({ "action": "complete", "attemptId": "att_v1" })
    );
    let after_pending: SignInPendingRes = decode(
        api::dispatch(&state, &host, SIGNIN_PENDING, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert!(after_pending.pending.is_none());
    let acct = host.accounts.lock().unwrap().get(&finished.account_id).unwrap().clone();
    assert_eq!(acct.state, AccountState::Active);
    assert_eq!(acct.label, "Pro");
    assert_eq!(acct.identity, "");
}

#[test]
fn vibe_complete_response_requires_completed_status_and_persist_result() {
    assert!(validate_complete_response(&json!({
        "_meta": {
            "browser-auth-delegated": {
                "status": "completed",
                "persistResult": "completed"
            }
        }
    }))
    .is_ok());

    for bad in [
        json!({}),
        json!({ "status": "completed", "persistResult": "completed" }),
        json!({ "_meta": { "browser-auth-delegated": { "status": "pending", "persistResult": "completed" } } }),
        json!({ "_meta": { "browser-auth-delegated": { "status": "completed", "persistResult": "failed" } } }),
        json!({ "_meta": { "browser-auth-delegated": { "status": "completed" } } }),
    ] {
        let err = validate_complete_response(&bad).expect_err("must reject incomplete auth");
        assert_eq!(err.code, "signin_failed", "{bad}");
    }
}

#[test]
fn read_whoami_email_reads_top_level_and_nested_account_email() {
    let dir = temp_data_dir("vibe-whoami");
    assert_eq!(read_whoami_email(&dir), "");

    let cache = dir.join("whoami_cache.json");
    fs::write(&cache, b"not json").unwrap();
    assert_eq!(read_whoami_email(&dir), "");

    fs::write(&cache, r#"{"email":"aria@mistral.example"}"#).unwrap();
    assert_eq!(read_whoami_email(&dir), "aria@mistral.example");

    fs::write(&cache, r#"{"account":{"email":"nested@mistral.example"}}"#).unwrap();
    assert_eq!(read_whoami_email(&dir), "nested@mistral.example");

    fs::write(&cache, r#"{"email":"  ","account":{"email":"nested@mistral.example"}}"#).unwrap();
    assert_eq!(read_whoami_email(&dir), "nested@mistral.example");

    fs::write(&cache, r#"{"account":{"email":""}}"#).unwrap();
    assert_eq!(read_whoami_email(&dir), "");
}

#[tokio::test]
async fn vibe_login_without_label_assigns_numbered_default_whoami_email_and_hides_reconnect() {
    let dir = temp_data_dir("vibe-login-default");
    let script = dir.join("fake-vibe-creds.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo 'vibe-acp 3.1.5'; exit 0; fi\n\
         read line1 || exit 1\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}'\n\
         read line2 || exit 1\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"attemptId\":\"att_v2\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=2\"}}}}'\n\
         read line3 || exit 1\n\
         [ -n \"$VIBE_HOME\" ] || exit 1\n\
         printf 'MISTRAL_API_KEY=tok\\n' > \"$VIBE_HOME/.env\"\n\
         printf '{\"account\":{\"email\":\"aria@mistral.example\"}}' > \"$VIBE_HOME/whoami_cache.json\"\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"status\":\"completed\",\"persistResult\":\"completed\"}}}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(script));
    let state = AgentCliState::new(dir, vec![vendor], crate::tests::test_process_runtime());
    let host = FakeHost::new();

    let _: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "mistral-vibe" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let finished: SignInFinishRes = decode(
        api::dispatch(&state, &host, SIGNIN_FINISH, json!({ "attempt_id": "att_v2", "input": "" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let acct = host.accounts.lock().unwrap().get(&finished.account_id).unwrap().clone();
    assert_eq!(acct.label, "Mistral Vibe 1");
    assert_eq!(acct.identity, "aria@mistral.example");
    assert_eq!(acct.state, AccountState::Active);
}

#[test]
fn vibe_binary_release_url_and_sha256_verification() {
    assert_eq!(VIBE_VERSION, "3.1.5");
    let url = release_url("x86_64").unwrap();
    assert!(url.ends_with("/v3.1.5/vibe-acp-linux-x86_64-3.1.5.tar.gz"));
    assert!(validate_release_url(&url).is_ok());
    assert!(validate_release_url("https://evil.example/vibe.tar.gz").is_err());
    assert!(release_url("riscv64").is_err());

    let payload = b"vibe-tarball-bytes";
    let digest: String = Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
    assert!(verify_sha256(payload, &digest).is_ok());
    assert!(verify_sha256(payload, &"0".repeat(64)).is_err());

    let dir = temp_data_dir("vibe-bin");
    let archive = dir.join("vibe.tar.gz");
    fs::write(&archive, payload).unwrap();
    assert!(verify_archive_file(&archive, &digest).is_ok());
    assert!(verify_archive_file(&archive, &"f".repeat(64)).is_err());
}

#[test]
fn vibe_vendor_properties_and_model_catalog_cache_with_fallback() {
    let dir = temp_data_dir("vibe-models");
    let vendor = VibeVendor::new(dir.join("vibe-acp"));
    assert!(!vendor.supports_mid_turn_steer());
    assert!(vendor.system_prompt_meta("anything").is_none());

    let fallback = vendor.list_models(Some(&dir));
    let fallback_ids: Vec<&str> = fallback.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        fallback_ids,
        [
            "mistral-large-4-0",
            "mistral-medium-3.5",
            "deepseek-v4-1-flash-1017",
        ]
    );
    assert_eq!(fallback[2].label.as_deref(), Some("DeepSeek V4.1 Flash 1017"));

    let acct_dir = dir.join("vibe_acct_1");
    fs::create_dir_all(&acct_dir).unwrap();
    fs::write(
        acct_dir.join("model_catalog_cache.json"),
        r#"{
            "old_hash": {
                "stored_at_timestamp": 1700000100,
                "payload": {"models": [{"id": "old-model", "label": "Old"}]}
            },
            "new_hash": {
                "stored_at_timestamp": 1700000900,
                "payload": {"models": [{"id": "devstral-2", "label": "Devstral 2"}]}
            }
        }"#,
    )
    .unwrap();
    let cached = vendor.list_models(Some(&dir));
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].id, "devstral-2");
    assert_eq!(cached[0].label.as_deref(), Some("Devstral 2"));
}

#[tokio::test]
async fn vibe_writes_per_session_agent_instructions_and_skips_turn_one_prepend() {
    assert_eq!(session_agent_name("ses_123"), "dyna-ses_123");
    assert_eq!(session_agent_name("../bad/id"), "dyna-___bad_id");
    assert_eq!(session_agent_name(""), "dyna");

    let host = FakeHost::new();
    seed_account(&host, "vibe_acct_1", "mistral-vibe", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(PathBuf::from("vibe-acp")));
    let state = test_state("vibe-sysprompt", vec![vendor], Arc::clone(&log));

    let _ = api::dispatch(
        &state,
        &host,
        "run_external_turn",
        json!({
            "session_id": "ses_v1",
            "turn_id": 1,
            "prompt": "say hi",
            "images": [],
            "system_prompt": "Line 1 \"quoted\" \\ path\nLine 2",
            "model_config": {
                "provider": "mistral-vibe",
                "model": "devstral-2",
                "account_id": "vibe_acct_1"
            },
        }),
    )
    .await
    .unwrap();

    let agent_path = state
        .data_dir
        .join("mistral-vibe/accounts/vibe_acct_1/agents/dyna-ses_v1.toml");
    let agent_toml = fs::read_to_string(&agent_path).unwrap();
    assert!(agent_toml.contains(r#"Line 1 \"quoted\" \\ path\nLine 2\n\n"#), "{agent_toml}");
    assert!(agent_toml.contains(DYNA_AGENT_INSTRUCTIONS), "{agent_toml}");

    let cfg_calls = log.params_for("session/set_config_option");
    assert_eq!(cfg_calls.len(), 2);
    assert_eq!(cfg_calls[0]["configId"], "agent");
    assert_eq!(cfg_calls[0]["value"], "dyna-ses_v1");
    assert_eq!(cfg_calls[1]["configId"], "model");
    assert_eq!(cfg_calls[1]["value"], "devstral-2");

    let prompt_calls = log.params_for("session/prompt");
    assert_eq!(prompt_calls[0]["prompt"][0]["text"], "say hi");
}

#[tokio::test]
async fn refused_vibe_agent_selection_never_submits_a_prompt() {
    use nacho_contracts::agent::ExternalTurnRes;

    for (code, expected) in [(-32601, "acp_-32601"), (403, "account_restricted")] {
        let host = FakeHost::new();
        let log = Arc::new(FakeAcpLog {
            agent_rpc_error: Some(json!({"code":code,"message":"Selection refused"})),
            ..Default::default()
        });
        let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(PathBuf::from("vibe-acp")));
        let state = test_state("vibe-agent-refused", vec![vendor], Arc::clone(&log));
        let res: ExternalTurnRes = decode(api::dispatch(
            &state,
            &host,
            "run_external_turn",
            json!({
                "session_id": "ses_v1",
                "turn_id": 1,
                "prompt": "say hi",
                "system_prompt": "Required instructions",
                "model_config": {"provider": "mistral-vibe", "model": "devstral-2", "account_id": "vibe_acct_1"}
            }),
        ).await.unwrap()).unwrap();
        assert_eq!(res.error_code.as_deref(), Some(expected));
        let config = log.params_for("session/set_config_option");
        assert_eq!(config.len(), 1);
        assert_eq!(config[0]["configId"], "agent");
        assert!(log.params_for("session/prompt").is_empty());
        assert!(
            crate::supervisor::persisted_acp_session(&host, "ses_v1")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn mistral_vibe_uses_the_mistral_svg_icon() {
    let vendor = crate::vibe::VibeVendor::new(PathBuf::from("vibe-acp"));
    let icon = vendor.provider().icon;
    assert!(icon.starts_with("<svg "), "{icon}");
    assert!(icon.contains(r#"viewBox="0 0 24 24""#), "{icon}");
    assert!(icon.contains("currentColor"), "{icon}");
    assert!(icon.contains(r#"<rect x="4.5" y="10.5" width="15" height="3"/>"#), "{icon}");
}
