use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use agent_cli_host::AgentCliHost;
use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use runtime_process::{
    AgentProcess, ProcessError, ProcessFuture, ProcessGuard, ProcessRuntime, ProcessSpawnSpec,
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
    MODEL_USAGE_SERVICE, UsageProbeConfig, claude_source_id, handle_refresh_requested,
    remove_account, sync_all_accounts, sync_all_vibe_accounts, sync_claude_summary,
    sync_vibe_summary, vibe_source_id,
};
use crate::vibe::{PROVIDER_ID as VIBE_PROVIDER_ID, VibeVendor};
use crate::vibe::budget::{
    VibeBudgetError, fetch_vibe_budget, parse_rfc3339_secs, parse_vibe_account,
};

#[cfg(unix)]
const SILENT_USAGE_PROBE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/silent-usage-probe.sh"
);

#[cfg(unix)]
const VIBE_APP_SERVER_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/vibe-app-server");
#[cfg(unix)]
const CLAUDE_USAGE_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/claude-usage.sh");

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

#[tokio::test]
async fn vibe_usage_sync_falls_back_to_unsupported_when_binary_missing_and_removes_on_delete() {
    let data_dir = temp_data_dir("vibe-missing-bin");
    let state = AgentCliState::new(
        data_dir,
        vec![Arc::new(VibeVendor::new(PathBuf::from(
            "/nonexistent/vibe-bin/vibe-acp",
        )))],
        crate::tests::test_process_runtime(),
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

    remove_account(&host, VIBE_PROVIDER_ID, "vibe_acct_1").await;
    let calls = host.usage_calls.lock().unwrap();
    assert_eq!(
        calls[2..],
        [(
            "remove_source".to_owned(),
            json!({"id": vibe_source_id("vibe_acct_1")}),
        )]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn vibe_app_server_pushes_live_budget_snapshot_and_handles_null_budget() {
    let data_dir = temp_data_dir("vibe-live-budget");
    let acp_bin = Path::new(VIBE_APP_SERVER_FIXTURE).with_file_name("vibe-acp");

    let host = SyncMockHost {
        accounts: vec![sample_vibe_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    let runtime = AgentCliHost::new();
    sync_vibe_summary(
        &host,
        UsageProbeConfig {
            data_dir: &data_dir,
            binary: Some(acp_bin.as_path()),
            timeout: Duration::from_secs(5),
            runtime: &runtime,
        },
        &sample_vibe_account(),
    )
    .await;
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "report_snapshot");
    let acct = &calls[1].1["accounts"][0];
    assert!(acct["unavailable"].is_null(), "{acct:#}");
    assert_eq!(acct["plan"], "Pro");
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
    let runtime = AgentCliHost::new();
    let err = fetch_vibe_budget(
        &runtime,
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
    let claude_bin = Path::new(CLAUDE_USAGE_FIXTURE);

    let host = SyncMockHost {
        accounts: vec![sample_claude_account()],
        usage_mounted: true,
        usage_calls: Mutex::new(Vec::new()),
    };
    let runtime = AgentCliHost::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        sync_claude_summary(
            &host,
            UsageProbeConfig {
                data_dir: &data_dir,
                binary: Some(claude_bin),
                timeout: Duration::from_secs(5),
                runtime: &runtime,
            },
            &sample_claude_account(),
        ),
    )
    .await
    .expect("mock Claude should not need the full shutdown grace");
    let calls = host.usage_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(calls[0].1["id"], claude_source_id("claude_acct_1"));
    assert_eq!(calls[0].1["kind"], "claude");
    assert_eq!(calls[0].1["mode"], "push");
    assert!(calls[0].1.get("token").is_none());

    assert_eq!(calls[1].0, "report_snapshot");
    let acct = &calls[1].1["accounts"][0];
    assert!(acct["unavailable"].is_null(), "{acct:#}");
    assert_eq!(acct["plan"], "Claude Max");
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
    assert!(
        data_dir
            .join("claude-code/accounts/claude_acct_1/probe-finished")
            .is_file(),
        "mock Claude should receive EOF and finish writing before the probe returns"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_stdio_probe_allows_exit_after_reply_timeout() {
    let data_dir = temp_data_dir("claude-timeout");
    std::fs::write(data_dir.join("no-usage-reply"), b"").unwrap();
    let runtime = AgentCliHost::new();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        fetch_claude_usage(
            &runtime,
            Path::new(CLAUDE_USAGE_FIXTURE),
            &data_dir,
            Duration::from_millis(120),
        ),
    )
    .await
    .expect("mock Claude should not need the full shutdown grace")
    .unwrap_err();
    assert_eq!(err, ClaudeUsageError::TimedOut, "{}", err.message());
    assert_eq!(err.reason(), "probe_failed");
    assert!(
        data_dir.join("probe-finished").is_file(),
        "mock Claude should receive EOF and finish writing even when the request times out"
    );
}

#[test]
fn claude_usage_parser_handles_unavailable_rate_limits_and_zero_spend_cap() {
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
        crate::tests::test_process_runtime(),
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
        crate::tests::test_process_runtime(),
    );
    let host = SyncMockHost {
        accounts: vec![sample_vibe_account(), sample_claude_account()],
        usage_mounted: false,
        usage_calls: Mutex::new(Vec::new()),
    };
    sync_all_accounts(&state, &host).await;
    remove_account(&host, VIBE_PROVIDER_ID, "vibe_acct_1").await;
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

struct SilentGuard {
    killed: Arc<AtomicBool>,
    peers: Mutex<Option<(tokio::io::DuplexStream, tokio::io::DuplexStream)>>,
}

impl ProcessGuard for SilentGuard {
    fn kill(&self) -> ProcessFuture<'_, io::Result<()>> {
        Box::pin(async {
            *self.peers.lock().unwrap() = None;
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn wait(&self) -> ProcessFuture<'_, io::Result<bool>> {
        Box::pin(std::future::pending())
    }
}

struct SilentRuntime {
    killed: Arc<AtomicBool>,
}

impl ProcessRuntime for SilentRuntime {
    fn spawn(
        &self,
        _spec: ProcessSpawnSpec,
    ) -> ProcessFuture<'_, Result<AgentProcess, ProcessError>> {
        let (stdin_w, stdin_r) = tokio::io::duplex(1024);
        let (stdout_w, stdout_r) = tokio::io::duplex(1024);
        let guard = Arc::new(SilentGuard {
            killed: self.killed.clone(),
            peers: Mutex::new(Some((stdin_r, stdout_w))),
        });
        Box::pin(async move {
            Ok(AgentProcess {
                stdin: Box::new(stdin_w),
                stdout: Box::new(stdout_r),
                stderr: None,
                guard,
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn claude_usage_probe_reaps_stuck_child_after_shutdown_grace() {
    let data_dir = temp_data_dir("claude-usage-guard-kill");
    let killed = Arc::new(AtomicBool::new(false));
    let runtime = SilentRuntime {
        killed: killed.clone(),
    };
    let reply_timeout = Duration::from_millis(50);
    let grace = Duration::from_secs(60);
    let started = tokio::time::Instant::now();
    let err = tokio::time::timeout(
        reply_timeout + grace + Duration::from_secs(1),
        fetch_claude_usage(&runtime, Path::new("claude"), &data_dir, reply_timeout),
    )
    .await
    .expect("a stuck probe must finish after bounded grace")
    .unwrap_err();
    assert_eq!(err, ClaudeUsageError::TimedOut);
    assert!(
        started.elapsed() >= reply_timeout + grace,
        "killed before grace expired"
    );
    assert!(
        killed.load(Ordering::SeqCst),
        "force kill must finish before returning"
    );
}

#[tokio::test]
async fn vibe_usage_probe_timeout_calls_process_guard_kill() {
    let data_dir = temp_data_dir("vibe-usage-guard-kill");
    let vibe_killed = Arc::new(AtomicBool::new(false));
    let vibe_runtime = SilentRuntime {
        killed: vibe_killed.clone(),
    };
    let vibe_err = fetch_vibe_budget(
        &vibe_runtime,
        Path::new("vibe-app-server"),
        &data_dir,
        Duration::from_millis(50),
    )
    .await
    .unwrap_err();
    assert_eq!(vibe_err, VibeBudgetError::TimedOut);
    assert!(vibe_killed.load(Ordering::SeqCst));
}

#[cfg(unix)]
fn relative_to_cwd(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let cwd_parts: Vec<_> = cwd.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let common = cwd_parts
        .iter()
        .zip(target_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel = PathBuf::new();
    for _ in common..cwd_parts.len() {
        rel.push("..");
    }
    for part in &target_parts[common..] {
        rel.push(part.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    assert!(rel.is_relative());
    rel
}

#[cfg(unix)]
#[tokio::test]
async fn usage_probes_preserve_inherited_cwd_for_relative_binaries() {
    let data_dir = temp_data_dir("usage-relative-binaries");
    let runtime = AgentCliHost::new();
    let rel_claude = relative_to_cwd(Path::new(CLAUDE_USAGE_FIXTURE));
    let claude = fetch_claude_usage(&runtime, &rel_claude, &data_dir, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(claude.plan.as_deref(), Some("Claude Max"));

    let rel_vibe = relative_to_cwd(Path::new(VIBE_APP_SERVER_FIXTURE));
    let vibe = fetch_vibe_budget(&runtime, &rel_vibe, &data_dir, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(vibe.plan.as_deref(), Some("Pro"));
}
