use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::claude::config::CREDENTIALS_FILE;
use crate::claude::oauth_refresh::ClaudeRefreshTracker;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::tests::temp_data_dir;
use crate::turn::AgentCliState;
use crate::usage_sync::{
    MODEL_USAGE_SERVICE, claude_source_id, handle_refresh_requested, remove_account,
    sync_all_accounts, sync_all_vibe_accounts, sync_claude_summary, sync_vibe_summary,
    vibe_source_id,
};
use crate::vibe::VibeVendor;
use crate::vibe::budget::{fetch_vibe_budget, parse_rfc3339_secs, parse_vibe_account};

struct SyncMockHost {
    accounts: Vec<AccountSummary>,
    usage_mounted: bool,
    usage_calls: Mutex<Vec<(String, Value)>>,
}

impl Host for SyncMockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let service = service.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            if service == ACCOUNTS_SERVICE && method == LIST_ACCOUNTS {
                let req: ListAccountsReq = serde_json::from_value(input).unwrap();
                let accounts = self
                    .accounts
                    .iter()
                    .filter(|a| {
                        req.provider_id
                            .as_deref()
                            .is_none_or(|p| p == a.provider_id)
                    })
                    .cloned()
                    .collect();
                return Ok(serde_json::to_value(ListAccountsRes { accounts }).unwrap());
            }
            if service == MODEL_USAGE_SERVICE {
                if !self.usage_mounted {
                    return Err(HostError::new("service_not_found", "not mounted"));
                }
                self.usage_calls.lock().unwrap().push((method, input));
                return Ok(json!({ "ok": true }));
            }
            Err(HostError::new("unknown_service", service))
        })
    }

    fn emit<'a>(
        &'a self,
        _topic: &'a str,
        _data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async { Ok(Value::Null) })
    }
}

fn sample_vibe_account() -> AccountSummary {
    AccountSummary {
        id: "vibe_acct_1".to_owned(),
        provider_id: "mistral-vibe".to_owned(),
        label: "Mistral Vibe 1".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        reason: None,
        created_at: 1,
        updated_at: 1,
    }
}

fn sample_claude_account() -> AccountSummary {
    AccountSummary {
        id: "claude_acct_1".to_owned(),
        provider_id: "claude-code".to_owned(),
        label: "Claude 1".to_owned(),
        identity: "aria@example.com".to_owned(),
        state: AccountState::Active,
        reason: None,
        created_at: 1,
        updated_at: 1,
    }
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct MockTokenServer {
    hits: Arc<AtomicUsize>,
    status: StatusCode,
    response: Value,
    seen_bodies: Arc<Mutex<Vec<Value>>>,
}

async fn spawn_mock_token_server(
    status: StatusCode,
    response: Value,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<Value>>>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(Mutex::new(Vec::new()));
    let state = Arc::new(MockTokenServer {
        hits: Arc::clone(&hits),
        status,
        response,
        seen_bodies: Arc::clone(&seen_bodies),
    });
    let app = Router::new()
        .route(
            "/v1/oauth/token",
            post(
                |AxumState(st): AxumState<Arc<MockTokenServer>>, Json(body): Json<Value>| async move {
                    st.hits.fetch_add(1, Ordering::SeqCst);
                    st.seen_bodies.lock().unwrap().push(body);
                    (st.status, Json(st.response.clone()))
                },
            ),
        )
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1/oauth/token"), hits, seen_bodies)
}

#[tokio::test]
async fn vibe_usage_sync_falls_back_to_unsupported_when_binary_missing_and_removes_on_delete() {
    let data_dir = temp_data_dir("vibe-missing-bin");
    let state = AgentCliState::new(
        data_dir,
        vec![Arc::new(VibeVendor::new(PathBuf::from(
            "/nonexistent/vibe-bin/vibe-acp",
        )))],
    );
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_vibe_accounts(&state, &host).await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], vibe_source_id("vibe_acct_1"));
    assert_eq!(calls[0].1["kind"], "mistral_vibe");
    assert_eq!(calls[0].1["mode"], "push");
    assert!(calls[0].1.get("token").is_none());
    assert!(calls[0].1.get("api_key").is_none());

    assert_eq!(calls[1].0, "report_snapshot");
    assert_eq!(calls[1].1["source_id"], vibe_source_id("vibe_acct_1"));
    assert_eq!(
        calls[1].1["accounts"][0]["unavailable"]["reason"],
        "unsupported"
    );

    remove_account(&host, "vibe_acct_1").await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(m, v)| m == "remove_source" && v["id"] == vibe_source_id("vibe_acct_1"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn vibe_app_server_pushes_live_budget_snapshot_and_handles_null_budget() {
    let data_dir = temp_data_dir("vibe-live-budget");
    let bin_dir = data_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let acp_bin = bin_dir.join("vibe-acp");
    let server_bin = bin_dir.join("vibe-app-server");
    fs::write(&acp_bin, "").unwrap();
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"vibe"}}}\n'
      ;;
    *'"method":"session/start"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"state":{"session":{"id":"sid-42"}}}}\n'
      ;;
    *'"method":"account/read"'*)
      if [ -z "$VIBE_HOME" ] || [ "$VIBE_HOME" != "$HOME" ] || [ "$VIBE_TEST_DISABLE_KEYRING" != "1" ]; then
        printf '{"jsonrpc":"2.0","id":3,"error":{"code":-1,"message":"bad env"}}\n'
      else
        printf '{"jsonrpc":"2.0","id":3,"result":{"account":{"status":"ready","plan":{"kind":"chat","name":"INDIVIDUAL","title":"Pro"},"budget":{"usagePercentage":0.004797,"resetAt":"2027-01-01T00:00:00Z","paygEnabled":false}}}}\n'
      fi
      ;;
  esac
done
"#;
    write_executable_script(&server_bin, script);

    let host = SyncMockHost {
        accounts: vec![sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_vibe_summary(
        &host,
        &data_dir,
        Some(acp_bin.as_path()),
        Duration::from_secs(5),
        &sample_vibe_account(),
    )
    .await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "report_snapshot");
    let acct = &calls[1].1["accounts"][0];
    assert_eq!(acct["plan"], "Pro");
    assert!(acct["unavailable"].is_null());
    assert_eq!(acct["windows"][0]["id"], "vibe_budget");
    assert_eq!(acct["windows"][0]["kind"], "monthly");
    assert_eq!(acct["windows"][0]["label"], "Vibe budget");
    let used = acct["windows"][0]["used_percent"].as_f64().unwrap();
    assert!((used - 0.004797).abs() < 1e-6);
    assert_eq!(acct["windows"][0]["resets_at"], 1_798_761_600);

    let null_err = parse_vibe_account(&json!({
        "status": "ready",
        "plan": { "kind": "api", "title": "API" },
        "budget": null
    }))
    .unwrap_err();
    assert_eq!(null_err.reason(), "unsupported");
}

#[cfg(unix)]
#[tokio::test]
async fn vibe_app_server_times_out_cleanly() {
    let data_dir = temp_data_dir("vibe-timeout");
    let server_bin = data_dir.join("vibe-app-server");
    write_executable_script(&server_bin, "#!/bin/sh\nsleep 10\n");
    let err = fetch_vibe_budget(&server_bin, &data_dir, Duration::from_millis(120))
        .await
        .unwrap_err();
    assert_eq!(err.reason(), "probe_failed");
    assert!(err.message().contains("Timed out"));
}

#[tokio::test]
async fn claude_oauth_refreshes_expired_token_atomically_and_backs_off_on_failure() {
    let data_dir = temp_data_dir("claude-oauth-refresh");
    let acct_dir = data_dir.join("claude-code").join("accounts").join("claude_acct_1");
    fs::create_dir_all(&acct_dir).unwrap();
    let creds_path = acct_dir.join(CREDENTIALS_FILE);
    fs::write(
        &creds_path,
        json!({
            "otherKey": "keep-me",
            "claudeAiOauth": {
                "accessToken": "old-access",
                "refreshToken": "old-refresh",
                "expiresAt": 1_700_000_000_000_i64,
                "subscriptionType": "max",
                "scopes": ["user:profile"]
            }
        })
        .to_string(),
    )
    .unwrap();

    let (url, hits, bodies) = spawn_mock_token_server(
        StatusCode::OK,
        json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 3600
        }),
    )
    .await;
    let tracker = ClaudeRefreshTracker::new(url);
    let now_ms = 1_700_000_100_000_i64;
    let info = tracker
        .ensure_fresh("claude_acct_1", &creds_path, false, now_ms)
        .await
        .unwrap();
    assert_eq!(info.access_token, "new-access");
    assert_eq!(info.plan.as_deref(), Some("Claude Max"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(bodies.lock().unwrap()[0]["grant_type"], "refresh_token");
    assert_eq!(bodies.lock().unwrap()[0]["refresh_token"], "old-refresh");

    let saved: Value = serde_json::from_slice(&fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(saved["otherKey"], "keep-me");
    assert_eq!(saved["claudeAiOauth"]["accessToken"], "new-access");
    assert_eq!(saved["claudeAiOauth"]["refreshToken"], "new-refresh");
    assert_eq!(saved["claudeAiOauth"]["subscriptionType"], "max");
    assert_eq!(saved["claudeAiOauth"]["scopes"][0], "user:profile");
    assert_eq!(saved["claudeAiOauth"]["expiresAt"], now_ms + 3_600_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&creds_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let fresh = tracker
        .ensure_fresh("claude_acct_1", &creds_path, false, now_ms + 60_000)
        .await
        .unwrap();
    assert_eq!(fresh.access_token, "new-access");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn claude_oauth_failure_records_backoff_and_keeps_existing_token() {
    let data_dir = temp_data_dir("claude-oauth-backoff");
    let creds_path = data_dir.join(CREDENTIALS_FILE);
    fs::write(
        &creds_path,
        json!({
            "claudeAiOauth": {
                "accessToken": "stale-access",
                "refreshToken": "rt-1",
                "expiresAt": 1_700_000_000_000_i64,
                "subscriptionType": "pro"
            }
        })
        .to_string(),
    )
    .unwrap();
    let (url, hits, _) =
        spawn_mock_token_server(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "boom" }))
            .await;
    let tracker = ClaudeRefreshTracker::new(url);
    let now_ms = 1_700_000_100_000_i64;
    let first = tracker
        .ensure_fresh("acct_b", &creds_path, false, now_ms)
        .await
        .unwrap();
    assert_eq!(first.access_token, "stale-access");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(tracker.backoff_until_secs("acct_b").unwrap() >= now_ms / 1000 + 30);

    let second = tracker
        .ensure_fresh("acct_b", &creds_path, false, now_ms + 5_000)
        .await
        .unwrap();
    assert_eq!(second.access_token, "stale-access");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let forced = tracker
        .ensure_fresh("acct_b", &creds_path, true, now_ms + 10_000)
        .await
        .unwrap();
    assert_eq!(forced.access_token, "stale-access");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn claude_code_usage_sync_and_refresh_requested_topic_routing() {
    let data_dir = temp_data_dir("claude-usage-sync");
    let acct_dir = data_dir
        .join("claude-code")
        .join("accounts")
        .join("claude_acct_1");
    fs::create_dir_all(&acct_dir).unwrap();
    fs::write(
        acct_dir.join(CREDENTIALS_FILE),
        json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat01-test-token",
                "subscriptionType": "max"
            }
        })
        .to_string(),
    )
    .unwrap();

    let host = SyncMockHost {
        accounts: vec![sample_claude_account(), sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    let state = AgentCliState::new(
        data_dir.clone(),
        vec![Arc::new(VibeVendor::new(PathBuf::from(
            "/nonexistent/vibe-bin/vibe-acp",
        )))],
    );
    sync_claude_summary(
        &host,
        &data_dir,
        &state.claude_refresh,
        &sample_claude_account(),
        false,
    )
    .await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], claude_source_id("claude_acct_1"));
    assert_eq!(calls[0].1["token"], "sk-ant-oat01-test-token");
    assert_eq!(calls[0].1["plan"], "Claude Max");

    host.usage_calls.lock().unwrap().clear();
    handle_refresh_requested(&state, &host, Some(&claude_source_id("claude_acct_1")), false).await;
    let targeted = host.usage_calls.lock().unwrap().clone();
    assert_eq!(targeted.len(), 1);
    assert_eq!(targeted[0].1["id"], claude_source_id("claude_acct_1"));

    host.usage_calls.lock().unwrap().clear();
    handle_refresh_requested(&state, &host, None, false).await;
    let full = host.usage_calls.lock().unwrap().clone();
    assert!(full.iter().any(|(_, v)| v["id"] == claude_source_id("claude_acct_1")));
    assert!(full.iter().any(|(_, v)| v["id"] == vibe_source_id("vibe_acct_1")));
}

#[tokio::test]
async fn usage_sync_silently_noops_when_model_usage_unmounted() {
    let data_dir = temp_data_dir("claude-usage-unmounted");
    let state = AgentCliState::new(
        data_dir,
        vec![Arc::new(VibeVendor::new(PathBuf::from(
            "/nonexistent/vibe-bin/vibe-acp",
        )))],
    );
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account(), sample_claude_account()],
        usage_mounted: false,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_accounts(&state, &host).await;
    remove_account(&host, "vibe_acct_1").await;
    assert!(host.usage_calls.lock().unwrap().is_empty());
}

#[test]
fn rfc3339_reset_at_parser_handles_utc_and_offsets() {
    assert_eq!(parse_rfc3339_secs("2027-01-01T00:00:00Z"), Some(1_798_761_600));
    assert_eq!(
        parse_rfc3339_secs("2027-01-01T02:00:00.500+02:00"),
        Some(1_798_761_600)
    );
    assert_eq!(parse_rfc3339_secs("not-a-date"), None);
}
