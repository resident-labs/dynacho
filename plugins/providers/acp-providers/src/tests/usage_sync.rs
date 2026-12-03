use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use serde_json::{Value, json};

use crate::claude::ClaudeVendor;
use crate::claude::usage::{
    ClaudeUsageError, fetch_claude_usage, parse_claude_get_usage, usage_probe_env,
};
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
use crate::vibe::budget::{
    VibeBudgetError, fetch_vibe_budget, parse_rfc3339_secs, parse_vibe_account,
};

#[cfg(unix)]
const SILENT_USAGE_PROBE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/silent-usage-probe.sh"
);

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
    let err = fetch_vibe_budget(
        Path::new(SILENT_USAGE_PROBE),
        &data_dir,
        Duration::from_millis(120),
    )
    .await
    .unwrap_err();
    assert_eq!(err, VibeBudgetError::TimedOut, "{}", err.message());
    assert_eq!(err.reason(), "probe_failed");
}

#[cfg(unix)]
#[tokio::test]
async fn claude_stdio_get_usage_pushes_live_snapshot_in_push_mode() {
    let data_dir = temp_data_dir("claude-stdio-usage");
    let bin_dir = data_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let claude_bin = bin_dir.join("claude");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_init","response":{}}}\n'
      ;;
    *'"subtype":"get_usage"'*)
      if [ -z "$CLAUDE_CONFIG_DIR" ] || [ "$DISABLE_AUTOUPDATER" != "1" ] || [ "$DISABLE_TELEMETRY" != "1" ] || [ -n "${CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC:-}" ]; then
        printf '{"type":"control_response","response":{"subtype":"error","request_id":"req_usage","error":"bad env"}}\n'
      else
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"req_usage","response":{"subscription_type":"max","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":22,"resets_at":"2026-12-07T15:00:00Z"},"seven_day":{"utilization":40,"utilization_precise":40.5,"resets_at":"2026-12-07T21:59:59.814979+00:00"},"seven_day_opus":{"utilization":15,"resets_at":"2026-12-07T21:59:59Z"},"seven_day_sonnet":null,"extra_usage":{"is_enabled":true,"monthly_limit":10000,"used_credits":2500,"utilization":25}}}}}\n'
      fi
      ;;
  esac
done
"#;
    write_executable_script(&claude_bin, script);

    let host = SyncMockHost {
        accounts: vec![sample_claude_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_claude_summary(
        &host,
        &data_dir,
        Some(claude_bin.as_path()),
        Duration::from_secs(5),
        &sample_claude_account(),
    )
    .await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], claude_source_id("claude_acct_1"));
    assert_eq!(calls[0].1["kind"], "claude");
    assert_eq!(calls[0].1["mode"], "push");
    assert!(calls[0].1.get("token").is_none());

    assert_eq!(calls[1].0, "report_snapshot");
    let acct = &calls[1].1["accounts"][0];
    assert_eq!(acct["plan"], "Claude Max");
    assert!(acct["unavailable"].is_null());
    let windows = acct["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 4);
    assert_eq!(windows[0]["id"], "five_hour");
    assert_eq!(windows[0]["label"], "Session");
    assert_eq!(windows[1]["id"], "seven_day");
    assert_eq!(windows[1]["used_percent"], 40.5);
    assert_eq!(windows[2]["id"], "seven_day_opus");
    assert_eq!(windows[2]["label"], "Weekly \u{00b7} Opus");
    assert_eq!(windows[3]["id"], "monthly_spend");
    assert_eq!(windows[3]["used_percent"], 25.0);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_stdio_probe_times_out_and_handles_unavailable_rate_limits() {
    let data_dir = temp_data_dir("claude-timeout");
    let err = fetch_claude_usage(
        Path::new(SILENT_USAGE_PROBE),
        &data_dir,
        Duration::from_millis(120),
    )
    .await
    .unwrap_err();
    assert_eq!(err, ClaudeUsageError::TimedOut, "{}", err.message());
    assert_eq!(err.reason(), "probe_failed");

    let unavail = parse_claude_get_usage(&json!({
        "subscription_type": "pro",
        "rate_limits_available": false,
        "rate_limits": null
    }))
    .unwrap_err();
    assert_eq!(unavail.reason(), "unsupported");

    let zero_cap = parse_claude_get_usage(&json!({
        "subscription_type": "max",
        "rate_limits_available": true,
        "rate_limits": {
            "seven_day": { "utilization": 100, "resets_at": "2026-12-07T22:00:00Z" },
            "extra_usage": { "is_enabled": true, "monthly_limit": 0, "used_credits": 0, "utilization": null }
        }
    }))
    .unwrap();
    assert!(zero_cap.zero_spend_cap);
}

#[tokio::test]
async fn claude_missing_binary_and_refresh_requested_topic_routing() {
    let data_dir = temp_data_dir("claude-missing-bin");
    let host = SyncMockHost {
        accounts: vec![sample_claude_account(), sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    let state = AgentCliState::new(
        data_dir,
        vec![
            Arc::new(ClaudeVendor::new(PathBuf::from(
                "/nonexistent/claude-bin/claude",
            ))),
            Arc::new(VibeVendor::new(PathBuf::from(
                "/nonexistent/vibe-bin/vibe-acp",
            ))),
        ],
    );
    handle_refresh_requested(&state, &host, Some(&claude_source_id("claude_acct_1"))).await;
    let targeted = host.usage_calls.lock().unwrap().clone();
    assert_eq!(targeted.len(), 2);
    assert_eq!(targeted[0].1["id"], claude_source_id("claude_acct_1"));
    assert_eq!(targeted[0].1["mode"], "push");
    assert_eq!(
        targeted[1].1["accounts"][0]["unavailable"]["reason"],
        "unsupported"
    );

    host.usage_calls.lock().unwrap().clear();
    handle_refresh_requested(&state, &host, None).await;
    let full = host.usage_calls.lock().unwrap().clone();
    assert!(full.iter().any(|(_, v)| v["id"] == claude_source_id("claude_acct_1")));
    assert!(full.iter().any(|(_, v)| v["id"] == vibe_source_id("vibe_acct_1")));
}

#[tokio::test]
async fn usage_sync_silently_noops_when_model_usage_unmounted() {
    let data_dir = temp_data_dir("claude-usage-unmounted");
    let state = AgentCliState::new(
        data_dir,
        vec![
            Arc::new(ClaudeVendor::new(PathBuf::from(
                "/nonexistent/claude-bin/claude",
            ))),
            Arc::new(VibeVendor::new(PathBuf::from(
                "/nonexistent/vibe-bin/vibe-acp",
            ))),
        ],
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

#[test]
fn claude_usage_probe_env_strips_nonessential_traffic_flag() {
    let base = vec![
        ("PATH".to_owned(), "/usr/bin".to_owned()),
        (
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
            "1".to_owned(),
        ),
    ];
    let env = usage_probe_env(&base, Path::new("/tmp/acct"), Path::new("/tmp/acct/tmp"));
    assert!(
        !env.iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"))
    );
    assert!(
        env.iter()
            .any(|(k, v)| k == "DISABLE_AUTOUPDATER" && v == "1")
    );
    assert!(
        env.iter()
            .any(|(k, v)| k == "DISABLE_TELEMETRY" && v == "1")
    );
}
