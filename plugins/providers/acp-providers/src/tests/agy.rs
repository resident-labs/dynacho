use std::fs;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dyna_accounts_contracts::{
    AccountState, SIGNIN_FINISH, SIGNIN_PENDING, SIGNIN_START, SignInFinishRes, SignInPendingRes,
    SignInStep,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha512};

use super::*;
use crate::agy::binary::{AGY_VERSION, manifest_url, validate_download_url, verify_binary_file, verify_sha512};
use crate::agy::config::{APP_DATA_DIR, build_clean_env, write_account_config};
use crate::agy::errors::{classify_text, safe_message};
use crate::agy::hook::{
    ALLOWED_MCP_SERVERS_ENV, evaluate_hook_input, parse_allowed_servers_env,
};
use crate::agy::login::{
    LoginManager, TOKEN_FILE, read_token_email, validate_auth_url, validate_paste,
};
use crate::agy::session_db::read_last_error_step;
use crate::agy::{AgyVendor, DISABLED_TOOLS_NOTE};
use crate::api;
use crate::vendor::TurnErrorKind;

fn write_error_db(account_dir: &Path, acp_sid: &str, step_type: i64, payload: &str) {
    let conv_dir = account_dir.join(APP_DATA_DIR).join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let db_path = conv_dir.join(format!("{acp_sid}.db"));
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_payload TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO steps (idx, step_type, step_payload) VALUES (1, ?1, ?2)",
        rusqlite::params![step_type, payload],
    )
    .unwrap();
}

#[test]
fn hook_allows_only_configured_mcp_and_denies_builtins_and_bad_json() {
    assert_eq!(parse_allowed_servers_env(None), vec!["sandbox"]);
    let servers = parse_allowed_servers_env(Some("sandbox, github, sandbox"));
    assert_eq!(servers, vec!["sandbox", "github"]);

    for allowed in [
        r#"{"toolCall":{"name":"mcp_sandbox_read_file","args":{}}}"#,
        r#"{"toolCall":{"name":"mcp_github_get_issue","args":{}}}"#,
        r#"{"toolCall":{"name":"call_mcp_tool","args":{"ServerName":"sandbox"}}}"#,
        r#"{"toolCall":{"name":"call_mcp_tool","args":{"serverName":"github"}}}"#,
    ] {
        assert_eq!(
            evaluate_hook_input(allowed, &servers)["decision"],
            "allow",
            "{allowed}"
        );
    }
    for denied in [
        "not json",
        r#"{"toolCall":{"name":"read_file"}}"#,
        r#"{"toolCall":{"name":"write_file"}}"#,
        r#"{"toolCall":{"name":"run_command"}}"#,
        r#"{"toolCall":{"name":"search_web"}}"#,
        r#"{"toolCall":{"name":"run_workflow"}}"#,
        r#"{"toolCall":{"name":"swarm"}}"#,
        r#"{"toolCall":{"name":"mcp_dyna_post","args":{}}}"#,
        r#"{"toolCall":{"name":"call_mcp_tool","args":{"ServerName":"other"}}}"#,
        r#"{"toolCall":{"name":"call_mcp_tool","args":{}}}"#,
    ] {
        assert_eq!(
            evaluate_hook_input(denied, &servers)["decision"],
            "deny",
            "{denied}"
        );
    }
}

#[test]
fn config_writes_hooks_and_settings_and_builds_clean_env() {
    let dir = temp_data_dir("agy-cfg");
    let tmp = dir.join("tmp");
    let allowed = vec!["sandbox".to_owned(), "github".to_owned()];
    write_account_config(&dir, "/usr/local/bin/dyna-agy-hook", &allowed).unwrap();

    let agent_md = fs::read_to_string(dir.join("config/agents/dyna.md")).unwrap();
    for field in [
        "excludeDefaultComponents: true",
        "inheritCustomizations: false",
        "inheritMcp: true",
        "tools: []",
        "skills: []",
        "plugins: []",
    ] {
        assert!(agent_md.contains(field), "missing {field}");
    }

    let hooks: Value =
        serde_json::from_slice(&fs::read(dir.join("config/hooks.json")).unwrap()).unwrap();
    assert_eq!(hooks["dyna-deny-builtins"]["PreToolUse"][0]["matcher"], "*");
    assert_eq!(
        hooks["dyna-deny-builtins"]["PreToolUse"][0]["hooks"][0]["command"],
        "/usr/local/bin/dyna-agy-hook"
    );

    let settings: Value =
        serde_json::from_slice(&fs::read(dir.join("antigravity-acp/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["toolPermission"], "strict");
    assert_eq!(settings["allowNonWorkspaceAccess"], false);
    assert_eq!(
        settings["permissions"]["allow"],
        json!(["mcp(sandbox/*)", "mcp(github/*)"])
    );

    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        ("GEMINI_API_KEY".to_owned(), "secret".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy:8080".to_owned()),
        ("DISPLAY".to_owned(), ":0".to_owned()),
        (ALLOWED_MCP_SERVERS_ENV.to_owned(), "spoofed".to_owned()),
    ];
    let env = build_clean_env(&base, &dir, &tmp, true);
    assert!(!env.iter().any(|(k, _)| matches!(
        k.as_str(),
        "GEMINI_API_KEY" | "HTTPS_PROXY" | "DISPLAY" | "DYNA_ALLOWED_MCP_SERVERS"
    )));
    assert!(env.iter().any(|(k, v)| k == "AGY_CLI_DISABLE_AUTO_UPDATE" && v == "true"));
    assert!(env.iter().any(|(k, _)| k == "SSH_CONNECTION"));
    assert!(env.iter().any(|(k, v)| k == "HOME" && v == &dir.to_string_lossy()));
}

#[test]
fn errors_and_session_db_classify_quota_restriction_broken_and_transient() {
    let now = 1_700_000_000;
    let acct = temp_data_dir("agy-db");
    write_error_db(
        &acct,
        "conv_quota",
        17,
        "Error 429, Message: reason:QUOTA_EXHAUSTED quotaResetTimeStamp:2026-12-01T10:00:00Z, Status: RESOURCE_EXHAUSTED",
    );
    let raw = read_last_error_step(&acct, "conv_quota").unwrap();
    assert!(matches!(
        classify_text(&raw, now),
        TurnErrorKind::UsageLimit { reset_at: Some(_), .. }
    ));
    assert!(matches!(
        classify_text("Error 429, Resets in 4m42s", now),
        TurnErrorKind::UsageLimit { reset_at: Some(ts), .. } if ts == now + 282
    ));
    assert!(matches!(
        classify_text("Error 403 VALIDATION_REQUIRED", now),
        TurnErrorKind::Restricted { .. }
    ));
    assert!(matches!(
        classify_text("SUBSCRIPTION_REQUIRED", now),
        TurnErrorKind::Restricted { .. }
    ));
    assert!(matches!(
        classify_text("INVALID_THINKING_SIGNATURE", now),
        TurnErrorKind::BrokenSession { .. }
    ));
    assert!(matches!(
        classify_text("Error 503 UNAVAILABLE", now),
        TurnErrorKind::Transient { .. }
    ));
}

#[test]
fn safe_message_redacts_urls_and_secrets() {
    let redacted = safe_message(
        "failed https://user:pw@example.com/v1?key=abc#frag Bearer tok123 sk-1234567890abcdef1234 api_key=mysecret",
    );
    assert!(redacted.contains("https://example.com/v1"));
    assert!(!redacted.contains("pw"));
    assert!(!redacted.contains("key=abc"));
    assert!(!redacted.contains("tok123"));
    assert!(!redacted.contains("sk-1234567890abcdef1234"));
    assert!(!redacted.contains("mysecret"));
}

#[tokio::test]
async fn login_rejects_path_traversal_reconnect_account_id() {
    let root = temp_data_dir("agy-login-bad-id");
    let script = write_fake_login_script(&root);
    let login = LoginManager::default();
    for bad in ["", "../escape", "a/b", "a\\b", "bad.id"] {
        let err = login
            .start_login(&script, &root, Some(bad.to_owned()))
            .await
            .expect_err("invalid reconnect_account_id must fail");
        assert_eq!(err.code, "invalid_account_id");
    }
}

#[test]
fn login_url_and_paste_validation_enforces_google_oauth_contract() {
    let valid_url = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=st123&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback";
    assert_eq!(validate_auth_url(valid_url).as_deref(), Some("st123"));
    assert!(validate_auth_url("https://evil.example/o/oauth2/auth?response_type=code&state=s&redirect_uri=https://antigravity.google/oauth-callback").is_none());
    assert!(validate_auth_url("https://accounts.google.com/o/oauth2/auth?response_type=code&state=a&state=b&redirect_uri=https://antigravity.google/oauth-callback").is_none());
    assert!(validate_auth_url("https://accounts.google.com/o/oauth2/auth?response_type=code&state=s&redirect_uri=https://other.example/cb").is_none());

    assert_eq!(validate_paste("st123", "4/0AbCdEf_123-xyz").as_deref(), Some("4/0AbCdEf_123-xyz"));
    let cb = "https://antigravity.google/oauth-callback?state=st123&code=mycode";
    assert_eq!(validate_paste("st123", cb).as_deref(), Some(cb));
    assert!(validate_paste("st123", "https://antigravity.google/oauth-callback?state=wrong&code=mycode").is_none());
    assert!(validate_paste("st123", "https://evil.example/oauth-callback?state=st123&code=mycode").is_none());
}

fn write_fake_login_script(dir: &Path) -> std::path::PathBuf {
    let script = dir.join("fake-agy.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         if [ \"$1\" = \"acp\" ] && [ \"$2\" = \"--help\" ]; then exit 0; fi\n\
         echo 'https://accounts.google.com/o/oauth2/auth?response_type=code&state=st_ok&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback'\n\
         read line || exit 1\n\
         [ -n \"$GEMINI_HOME\" ] || exit 1\n\
         mkdir -p \"$GEMINI_HOME/antigravity-acp\"\n\
         printf 'opaque-token-bytes' > \"$GEMINI_HOME/antigravity-acp/antigravity-oauth-token\"\n\
         exit 0\n",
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
async fn login_flow_copies_opaque_token_and_cleans_scratch_dir() {
    let dir = temp_data_dir("agy-login");
    let script = write_fake_login_script(&dir);
    let vendor: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(script, "dyna-agy-hook"));
    let state = AgentCliState::new(dir.clone(), vec![vendor]);
    let host = FakeHost::new();

    let started: dyna_accounts_contracts::PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "antigravity" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(started.step, SignInStep::OAuthLink { .. }));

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
            json!({ "attempt_id": started.attempt_id, "input": "4/0valid_code", "label": "Personal" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let token_path = dir
        .join("antigravity/accounts")
        .join(&finished.account_id)
        .join(APP_DATA_DIR)
        .join(TOKEN_FILE);
    assert_eq!(fs::read(&token_path).unwrap(), b"opaque-token-bytes");
    let after_pending: SignInPendingRes = decode(
        api::dispatch(&state, &host, SIGNIN_PENDING, Value::Null).await.unwrap(),
    )
    .unwrap();
    assert!(after_pending.pending.is_none());
    let acct = host.accounts.lock().unwrap().get(&finished.account_id).unwrap().clone();
    assert_eq!(acct.state, AccountState::Active);
    assert_eq!(acct.label, "Personal");
    assert_eq!(acct.identity, "");
}

fn fake_jwt_with_payload(payload: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
    format!("{header}.{body}.sig")
}

#[test]
fn read_token_email_extracts_direct_email_and_jwt_id_token_email() {
    let dir = temp_data_dir("agy-token-email");
    assert_eq!(read_token_email(&dir.join("missing")), "");

    let path = dir.join(TOKEN_FILE);
    fs::write(&path, b"opaque-token-bytes").unwrap();
    assert_eq!(read_token_email(&path), "");

    fs::write(&path, r#"{"email":"aria@example.com"}"#).unwrap();
    assert_eq!(read_token_email(&path), "aria@example.com");

    let jwt = fake_jwt_with_payload(&json!({ "sub": "123", "email": "jwt@example.com" }));
    fs::write(&path, serde_json::to_vec(&json!({ "email": "  ", "id_token": jwt })).unwrap())
        .unwrap();
    assert_eq!(read_token_email(&path), "jwt@example.com");

    let empty_jwt = fake_jwt_with_payload(&json!({ "sub": "123", "email": "" }));
    fs::write(&path, serde_json::to_vec(&json!({ "id_token": empty_jwt })).unwrap()).unwrap();
    assert_eq!(read_token_email(&path), "");
}

#[tokio::test]
async fn login_flow_without_label_assigns_numbered_default_and_jwt_identity() {
    let dir = temp_data_dir("agy-login-default");
    let jwt = fake_jwt_with_payload(&json!({ "email": "aria@google.example" }));
    let token_json = serde_json::to_string(&json!({ "id_token": jwt })).unwrap();
    let script = dir.join("fake-agy-jwt.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"acp\" ] && [ \"$2\" = \"--help\" ]; then exit 0; fi\n\
             echo 'https://accounts.google.com/o/oauth2/auth?response_type=code&state=st_jwt&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback'\n\
             read line || exit 1\n\
             [ -n \"$GEMINI_HOME\" ] || exit 1\n\
             mkdir -p \"$GEMINI_HOME/antigravity-acp\"\n\
             printf '%s' '{token_json}' > \"$GEMINI_HOME/antigravity-acp/antigravity-oauth-token\"\n\
             exit 0\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let vendor: Arc<dyn AcpVendor> = Arc::new(AgyVendor::new(script, "dyna-agy-hook"));
    let state = AgentCliState::new(dir, vec![vendor]);
    let host = FakeHost::new();

    let started: dyna_accounts_contracts::PendingSignIn = decode(
        api::dispatch(&state, &host, SIGNIN_START, json!({ "provider_id": "antigravity" }))
            .await
            .unwrap(),
    )
    .unwrap();
    let finished: SignInFinishRes = decode(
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
    let acct = host.accounts.lock().unwrap().get(&finished.account_id).unwrap().clone();
    assert_eq!(acct.label, "Antigravity 1");
    assert_eq!(acct.identity, "aria@google.example");
    assert_eq!(acct.state, AccountState::Active);
}

#[test]
fn binary_manifest_url_download_url_and_sha512_verification() {
    assert_eq!(AGY_VERSION, "1.5.18");
    assert!(manifest_url("linux-x64").unwrap().ends_with("/manifests/linux-x64.json"));
    assert!(manifest_url("../bad").is_err());

    assert!(validate_download_url("https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.18/antigravity-linux-x64").is_ok());
    assert!(validate_download_url("https://evil.example/antigravity").is_err());
    assert!(validate_download_url("https://storage.googleapis.com/antigravity-public/antigravity-cli/../secret").is_err());

    let payload = b"antigravity-binary-bytes";
    let digest: String = Sha512::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
    assert!(verify_sha512(payload, &digest).is_ok());
    assert!(verify_sha512(payload, &"0".repeat(128)).is_err());

    let dir = temp_data_dir("agy-bin");
    let bin = dir.join("antigravity");
    fs::write(&bin, payload).unwrap();
    assert!(verify_binary_file(&bin, &digest).is_ok());
    assert!(verify_binary_file(&bin, &"f".repeat(128)).is_err());
}

#[test]
fn antigravity_uses_the_gemini_icon() {
    let vendor = AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook");
    let icon = vendor.provider().icon;
    assert!(icon.starts_with("<svg"), "{icon}");
    assert!(icon.contains("M12 2c.7 5.2 4.8 9.3 10 10"));
}

#[test]
fn system_prompt_meta_always_includes_disabled_tools_note() {
    let vendor = AgyVendor::new(PathBuf::from("agy"), "dyna-agy-hook");

    for empty in ["", "   \n\t  "] {
        let meta = vendor.system_prompt_meta(empty).expect("note must be returned");
        let append = meta["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .unwrap();
        assert_eq!(append, DISABLED_TOOLS_NOTE);
        assert!(append.contains("run_command"));
        assert!(append.contains("sandbox_*"));
    }

    let meta = vendor
        .system_prompt_meta("  You are a Dyna agent.  ")
        .expect("meta");
    let append = meta["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .unwrap();
    assert!(append.starts_with("You are a Dyna agent.\n\n"), "{append}");
    assert!(append.ends_with(DISABLED_TOOLS_NOTE), "{append}");
}
