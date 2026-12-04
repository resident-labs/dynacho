use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{PendingSignIn, SIGNIN_FINISH, SIGNIN_START, SignInFinishRes};
use serde_json::json;

use super::*;
use crate::agy::AgyVendor;
use crate::api;
use crate::claude::ClaudeVendor;
use crate::claude::config::build_clean_env as claude_clean_env;
use crate::installer::version_check_env;
use crate::vibe::VibeVendor;

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn assert_logged_paths_confined(log_path: &Path, data_dir: &Path, expected_invocations: usize) {
    let raw = fs::read_to_string(log_path).expect("env log must exist");
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        lines.len() >= expected_invocations,
        "expected at least {expected_invocations} invocations, got {}: {lines:?}",
        lines.len()
    );
    let prefix = data_dir.to_string_lossy();
    for line in lines {
        for pair in line.split('|') {
            let (key, value) = pair.split_once('=').unwrap();
            assert!(
                !value.is_empty() && value.starts_with(prefix.as_ref()),
                "{key} escaped data_dir {prefix}: {value:?}"
            );
        }
    }
}

#[test]
fn version_check_env_and_claude_clean_env_override_inherited_vendor_homes() {
    let data = temp_data_dir("iso-env");
    let canary = temp_data_dir("iso-canary");
    let canary_str = canary.to_string_lossy().into_owned();
    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("HOME".to_owned(), canary_str.clone()),
        ("GEMINI_HOME".to_owned(), canary_str.clone()),
        ("VIBE_HOME".to_owned(), canary_str.clone()),
        ("CLAUDE_CONFIG_DIR".to_owned(), canary_str.clone()),
        ("TMPDIR".to_owned(), canary_str.clone()),
    ];

    let check_env = version_check_env(&base, &data);
    let expected_home = data.join("cli").join("home").to_string_lossy().into_owned();
    for key in ["HOME", "GEMINI_HOME", "VIBE_HOME", "CLAUDE_CONFIG_DIR"] {
        let vals: Vec<&str> = check_env
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(vals, vec![expected_home.as_str()], "key {key}");
    }
    assert!(check_env.iter().all(|(_, v)| v != &canary_str));
    assert!(check_env
        .iter()
        .any(|(k, v)| k == "AGY_CLI_DISABLE_AUTO_UPDATE" && v == "true"));
    assert!(check_env
        .iter()
        .any(|(k, v)| k == "DISABLE_AUTOUPDATER" && v == "1"));

    let acct = data.join("acct");
    let claude_env = claude_clean_env(&base, &acct, &data.join("tmp"), true);
    let acct_str = acct.to_string_lossy().into_owned();
    assert!(claude_env.iter().any(|(k, v)| k == "HOME" && v == &acct_str));
    assert!(claude_env
        .iter()
        .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == &acct_str));
}

#[tokio::test]
async fn agy_login_never_writes_outside_data_dir_even_without_help_guard() {
    let dir = temp_data_dir("iso-agy");
    let log = dir.join("env.log");
    let script = dir.join("unguarded-agy.sh");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n\
             printf 'HOME=%s|GEMINI_HOME=%s\\n' \"$HOME\" \"$GEMINI_HOME\" >> '{log}'\n\
             echo 'https://accounts.google.com/o/oauth2/auth?response_type=code&state=st_iso&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback'\n\
             read line\n\
             mkdir -p \"$GEMINI_HOME/antigravity-acp\"\n\
             printf 'tok' > \"$GEMINI_HOME/antigravity-acp/antigravity-oauth-token\"\n\
             exit 0\n",
            log = log.display()
        ),
    );
    let vendor: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(script, "dyna-agy-hook"));
    let state = AgentCliState::new(dir.clone(), vec![vendor], crate::tests::test_process_runtime());
    let host = FakeHost::new();

    let started: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "antigravity" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let _: SignInFinishRes = decode(
        api::dispatch(
            &state,
            &host,
            SIGNIN_FINISH,
            json!({ "attempt_id": started.attempt_id, "input": "4/0valid_code" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    assert_logged_paths_confined(&log, &dir, 2);
}

#[tokio::test]
async fn vibe_login_never_writes_outside_data_dir_even_without_version_guard() {
    let dir = temp_data_dir("iso-vibe");
    let log = dir.join("env.log");
    let script = dir.join("unguarded-vibe.sh");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n\
             printf 'HOME=%s|VIBE_HOME=%s\\n' \"$HOME\" \"$VIBE_HOME\" >> '{log}'\n\
             read line1\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":1}}}}'\n\
             read line2\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"_meta\":{{\"browser-auth-delegated\":{{\"attemptId\":\"att_iso\",\"signInUrl\":\"https://console.mistral.ai/vibe/login?id=9\"}}}}}}}}'\n\
             read line3\n\
             printf 'MISTRAL_API_KEY=tok\\n' > \"$VIBE_HOME/.env\"\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"_meta\":{{\"browser-auth-delegated\":{{\"status\":\"completed\",\"persistResult\":\"completed\"}}}}}}}}'\n",
            log = log.display()
        ),
    );
    let vendor: Arc<dyn AcpVendor> = Arc::new(VibeVendor::new(script));
    let state = AgentCliState::new(dir.clone(), vec![vendor], crate::tests::test_process_runtime());
    let host = FakeHost::new();

    let _: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "mistral-vibe" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let _: SignInFinishRes = decode(
        api::dispatch(&state, &host, SIGNIN_FINISH, json!({ "attempt_id": "att_iso", "input": "" }))
            .await
            .unwrap(),
    )
    .unwrap();

    assert_logged_paths_confined(&log, &dir, 2);
}

#[tokio::test]
async fn claude_login_never_writes_outside_data_dir() {
    let dir = temp_data_dir("iso-claude");
    let log = dir.join("env.log");
    let script: PathBuf = dir.join("fake-claude-iso.sh");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n\
             printf 'HOME=%s|CLAUDE_CONFIG_DIR=%s\\n' \"$HOME\" \"$CLAUDE_CONFIG_DIR\" >> '{log}'\n\
             if [ \"$1\" = \"--version\" ]; then echo '2.1.300'; exit 0; fi\n\
             echo 'https://claude.ai/oauth/authorize?client_id=test&state=s1'\n\
             read code || exit 1\n\
             printf '{{\"claudeAiOauth\":{{\"accessToken\":\"tok\"}}}}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n\
             exit 0\n",
            log = log.display()
        ),
    );
    let vendor: Arc<dyn AcpVendor> = Arc::new(ClaudeVendor::new(script));
    let state = AgentCliState::new(dir.clone(), vec![vendor], crate::tests::test_process_runtime());
    let host = FakeHost::new();

    let started: PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "claude-code" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let _: SignInFinishRes = decode(
        api::dispatch(
            &state,
            &host,
            SIGNIN_FINISH,
            json!({ "attempt_id": started.attempt_id, "input": "valid_code#s1" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    assert_logged_paths_confined(&log, &dir, 2);
}
