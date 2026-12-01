use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{
    ACCOUNTS_SNAPSHOT, AccountAction, AccountState, AccountsSnapshot, PendingSignIn, SIGNIN_FINISH,
    SIGNIN_START, SignInFinishRes, SignInStep,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::api;
use crate::vendor::TurnErrorKind;
use crate::vibe::VibeVendor;
use crate::vibe::binary::{
    VIBE_VERSION, release_url, validate_release_url, verify_archive_file, verify_sha256,
};
use crate::vibe::config::{
    DISABLED_TOOLS, DYNA_AGENT_INSTRUCTIONS, build_clean_env, write_account_config,
};
use crate::vibe::errors::{classify_error, parse_account_budget};
use crate::vibe::login::{read_whoami_email, validate_reconnect_id, validate_signin_url};

#[test]
fn vibe_config_writes_explicit_disabled_tools_agent_toml_and_isolated_env() {
    let dir = temp_data_dir("vibe-cfg");
    let tmp = dir.join("tmp");
    write_account_config(&dir).unwrap();

    let cfg = fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(!cfg.contains("disabled_tools = [\"*\"]"));
    assert!(cfg.contains("default_approval_policy = \"auto-approve\""));
    assert!(cfg.contains("default_agent = \"dyna\""));
    assert!(cfg.contains("enable_update_checks = false"));
    assert!(cfg.contains("enable_auto_update = false"));
    assert!(cfg.contains("include_project_context = false"));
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
fn vibe_errors_classify_rate_limit_budget_restricted_and_transient() {
    let now = 1_700_000_000;
    for limit_msg in [
        "acp_-31001: Rate limit exceeded for mistral (model: devstral-2).",
        "Rate limit exceeded for mistral (model: devstral-2).",
        "acp_-32603: Monthly usage limit exceeded for this account.",
        "Monthly budget exhausted, please upgrade.",
    ] {
        assert!(
            matches!(classify_error(limit_msg, None, now), TurnErrorKind::UsageLimit { .. }),
            "{limit_msg}"
        );
    }

    let account_view = json!({
        "budget": {
            "usage_percentage": 100.0,
            "reset_at": "2026-12-02T00:00:00Z"
        }
    });
    let budget = parse_account_budget(&account_view).unwrap();
    assert_eq!(budget.usage_percentage, 100.0);
    assert!(budget.reset_at.is_some());
    assert!(matches!(
        classify_error("acp_-32603: internal error", Some(&account_view), now),
        TurnErrorKind::UsageLimit { reset_at: Some(_), .. }
    ));

    assert!(matches!(
        classify_error("HTTP 403 account suspended", None, now),
        TurnErrorKind::Restricted { .. }
    ));
    assert!(matches!(
        classify_error("HTTP 503 UNAVAILABLE", None, now),
        TurnErrorKind::Transient { .. }
    ));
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
         read line1\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}'\n\
         read line2\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"attemptId\":\"att_v1\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=1\"}}}}'\n\
         read line3\n\
         printf 'MISTRAL_API_KEY=tok\\n' > \"$VIBE_HOME/.env\"\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"status\":\"completed\"}}'\n",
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
    let state = AgentCliState::new(dir, vec![vendor]);
    let host = FakeHost::new();

    let started: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "mistral-vibe" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(started.attempt_id, "att_v1");
    assert!(matches!(started.step, SignInStep::BrowserPoll { .. }));

    let snap: AccountsSnapshot = decode(
        api::dispatch(&state, &host, ACCOUNTS_SNAPSHOT, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert!(snap.pending_signin.is_some());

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
    let after: AccountsSnapshot = decode(
        api::dispatch(&state, &host, ACCOUNTS_SNAPSHOT, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert!(after.pending_signin.is_none());
    assert_eq!(after.accounts[0].state, AccountState::Active);
    assert_eq!(after.accounts[0].label, "Pro");
    assert_eq!(after.accounts[0].identity, "");
    assert!(!after.accounts[0].actions.contains(&AccountAction::Reconnect));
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
         read line1\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}'\n\
         read line2\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"_meta\":{\"browser-auth-delegated\":{\"attemptId\":\"att_v2\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=2\"}}}}'\n\
         read line3\n\
         printf 'MISTRAL_API_KEY=tok\\n' > \"$VIBE_HOME/.env\"\n\
         printf '{\"account\":{\"email\":\"aria@mistral.example\"}}' > \"$VIBE_HOME/whoami_cache.json\"\n\
         echo '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"status\":\"completed\"}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(script));
    let state = AgentCliState::new(dir, vec![vendor]);
    let host = FakeHost::new();

    let _: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "mistral-vibe" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let _: SignInFinishRes = decode(
        api::dispatch(&state, &host, SIGNIN_FINISH, json!({ "attempt_id": "att_v2", "input": "" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let after: AccountsSnapshot = decode(
        api::dispatch(&state, &host, ACCOUNTS_SNAPSHOT, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert_eq!(after.accounts[0].label, "Mistral Vibe 1");
    assert_eq!(after.accounts[0].identity, "aria@mistral.example");
    assert!(!after.accounts[0].actions.contains(&AccountAction::Reconnect));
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
    assert_eq!(fallback_ids, ["mistral-large-4-0", "mistral-medium-3.5"]);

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
