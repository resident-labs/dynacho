use serde_json::json;

use crate::model::{
    UsageProviderKind, UsageSourceConfig, UsageSourceMode, UsageUnavailableReason, UsageWindowKind,
};
use crate::providers;
use crate::tests::MockHost;

const NOW: i64 = 1_791_291_600;

fn source(kind: UsageProviderKind) -> UsageSourceConfig {
    UsageSourceConfig {
        id: format!("{kind:?}").to_ascii_lowercase(),
        label: kind.display_name().to_owned(),
        kind,
        enabled: true,
        mode: UsageSourceMode::Poll,
        endpoint: None,
        token: Some("tok-test".to_owned()),
        api_key: None,
        workspace_id: None,
        directory: None,
        plan: None,
    }
}

#[tokio::test]
async fn codex_parses_windows_headers_and_free_monthly_fallback() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "used_percent": 34.5, "reset_at": 1_791_300_000, "limit_window_seconds": 18000 },
                "secondary_window": { "used_percent": 18.0, "reset_at": 1_791_800_000, "limit_window_seconds": 604800 }
            },
            "individualLimit": { "remainingPercent": 60.0, "resetsAt": 1_793_000_000 }
        })
        .to_string(),
    );
    let mut src = source(UsageProviderKind::Codex);
    src.workspace_id = Some("ws_123".to_owned());
    let snap = providers::poll_source(&host, &src, NOW).await;
    assert!(snap.error.is_none());
    let acct = &snap.accounts[0];
    assert_eq!(acct.plan.as_deref(), Some("ChatGPT Plus"));
    assert_eq!(acct.windows.len(), 3);
    assert_eq!(acct.windows[0].kind, UsageWindowKind::Session);
    assert_eq!(acct.windows[0].used_percent, 34.5);
    assert_eq!(acct.windows[1].kind, UsageWindowKind::Weekly);
    assert_eq!(acct.windows[2].id, "individual");
    assert_eq!(acct.windows[2].used_percent, 40.0);

    let reqs = host.http_requests.lock().unwrap();
    assert_eq!(reqs[0].url, providers::codex::CODEX_USAGE_URL);
    assert_eq!(
        reqs[0].headers.get("Chatgpt-Account-Id").map(String::as_str),
        Some("ws_123")
    );
    assert_eq!(
        reqs[0].headers.get("OpenAI-Beta").map(String::as_str),
        Some("codex-1")
    );
}

#[tokio::test]
async fn claude_parses_five_hour_seven_day_scoped_and_spend() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "five_hour": { "utilization": 22.0, "resets_at": "2026-10-06T16:00:00Z" },
            "seven_day": { "utilization": 55.0, "resets_at": "2026-10-13T12:00:00Z" },
            "limits": [{
                "kind": "weekly_scoped",
                "percent": 15.0,
                "resets_at": "2026-10-13T12:00:00Z",
                "scope": { "model": { "display_name": "Opus" } }
            }],
            "spend": {
                "enabled": true,
                "used": { "amount_minor": 2500, "currency": "USD", "exponent": 2 },
                "limit": { "amount_minor": 10000, "currency": "USD", "exponent": 2 }
            }
        })
        .to_string(),
    );
    let src = source(UsageProviderKind::Claude);
    let snap = providers::poll_source(&host, &src, NOW).await;
    assert!(snap.error.is_none());
    let acct = &snap.accounts[0];
    assert_eq!(acct.windows.len(), 4);
    assert_eq!(acct.windows[0].label, "Session");
    assert_eq!(acct.windows[1].label, "Weekly");
    assert_eq!(acct.windows[2].label, "Weekly · Opus");
    assert_eq!(acct.windows[3].label, "Monthly spend");
    assert_eq!(acct.windows[3].used_percent, 25.0);

    let reqs = host.http_requests.lock().unwrap();
    assert_eq!(reqs[0].url, providers::claude::CLAUDE_USAGE_URL);
    assert_eq!(
        reqs[0].headers.get("anthropic-beta").map(String::as_str),
        Some(providers::claude::CLAUDE_BETA_HEADER)
    );
}

#[tokio::test]
async fn opencode_go_handles_403_unsupported_and_workspace_budgets() {
    let host = MockHost::new(NOW);
    host.push_http(403, "{}");
    let go_snap = providers::poll_source(&host, &source(UsageProviderKind::OpenCodeGo), NOW).await;
    assert_eq!(
        go_snap.accounts[0].unavailable.as_ref().unwrap().reason,
        UsageUnavailableReason::Unsupported
    );

    host.push_http(
        200,
        json!({
            "location": { "directory": "/repo" },
            "data": {
                "workspace": { "id": "ws1", "name": "Team", "usageURL": "https://opencode.ai/u" },
                "go": {
                    "rolling": { "percent": 10, "limited": false, "resetsAt": 1_791_300_000_000_i64 },
                    "weekly": { "percent": 20, "limited": true, "resetsAt": 1_791_800_000_000_i64 },
                    "monthly": { "percent": 5, "limited": false, "resetsAt": 1_793_000_000_000_i64 }
                },
                "budgets": [{
                    "id": "b1",
                    "limit": 100,
                    "spent": 45,
                    "scope": "combined",
                    "per": "set",
                    "coverage": "all",
                    "models": [],
                    "shared": true,
                    "resetsAt": 1_793_000_000_000_i64
                }]
            }
        })
        .to_string(),
    );
    let mut ws = source(UsageProviderKind::OpenCodeWorkspace);
    ws.endpoint = Some("https://opencode.local".to_owned());
    ws.directory = Some("/repo".to_owned());
    let ws_snap = providers::poll_source(&host, &ws, NOW).await;
    let acct = &ws_snap.accounts[0];
    assert_eq!(acct.plan.as_deref(), Some("Team"));
    assert_eq!(acct.windows.len(), 4);
    assert_eq!(acct.windows[1].used_percent, 100.0);
    assert_eq!(acct.windows[3].label, "Console · Shared · All spend");
    assert_eq!(acct.windows[3].used_percent, 45.0);
}

#[tokio::test]
async fn grok_defaults_omitted_zero_percent_on_valid_period() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "config": {
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-10-01T00:00:00Z",
                    "end": "2026-10-08T00:00:00Z"
                }
            }
        })
        .to_string(),
    );
    let snap = providers::poll_source(&host, &source(UsageProviderKind::Grok), NOW).await;
    assert!(snap.error.is_none());
    let win = &snap.accounts[0].windows[0];
    assert_eq!(win.kind, UsageWindowKind::Weekly);
    assert_eq!(win.label, "Weekly");
    assert_eq!(win.used_percent, 0.0);
    assert_eq!(win.window_duration_mins, Some(7 * 24 * 60));
}

#[tokio::test]
async fn cursor_exchanges_api_key_and_parses_three_windows() {
    let host = MockHost::new(NOW);
    host.push_http(200, json!({ "accessToken": "exchanged-jwt" }).to_string());
    host.push_http(
        200,
        json!({
            "billingCycleStart": 1_790_000_000_000_i64,
            "billingCycleEnd": 1_792_592_000_000_i64,
            "planUsage": {
                "totalPercentUsed": 62.5,
                "autoPercentUsed": 50.0,
                "apiPercentUsed": 75.0
            }
        })
        .to_string(),
    );
    let mut src = source(UsageProviderKind::Cursor);
    src.token = None;
    src.api_key = Some("cursor-api-key".to_owned());
    let snap = providers::poll_source(&host, &src, NOW).await;
    assert!(snap.error.is_none());
    let acct = &snap.accounts[0];
    assert_eq!(acct.windows.len(), 3);
    assert_eq!(acct.windows[0].label, "Overall");
    assert_eq!(acct.windows[1].label, "Cursor Models");
    assert_eq!(acct.windows[2].label, "Other Models");

    let reqs = host.http_requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].url.ends_with("/auth/exchange_user_api_key"));
    assert_eq!(
        reqs[1].headers.get("Authorization").map(String::as_str),
        Some("Bearer exchanged-jwt")
    );
}

#[tokio::test]
async fn cliproxy_polls_codex_claude_grok_and_lists_unread_providers() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "files": [
                {
                    "id": "codex-1.json",
                    "auth_index": "0",
                    "provider": "codex",
                    "email": "a@example.com",
                    "id_token": { "chatgpt_account_id": "ws1", "plan_type": "pro" }
                },
                {
                    "id": "other-1.json",
                    "auth_index": "1",
                    "provider": "gemini"
                }
            ]
        })
        .to_string(),
    );
    host.push_http(
        200,
        json!({
            "status_code": 200,
            "body": json!({
                "rate_limit": {
                    "primary_window": { "used_percent": 15.0, "reset_at": 1_791_300_000 }
                }
            })
            .to_string()
        })
        .to_string(),
    );
    let mut src = source(UsageProviderKind::CliProxy);
    src.endpoint = Some("https://hub.example/management.html".to_owned());
    let snap = providers::poll_source(&host, &src, NOW).await;
    assert!(snap.error.is_none());
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].provider, UsageProviderKind::Codex);
    assert_eq!(snap.accounts[0].plan.as_deref(), Some("ChatGPT Pro"));
    assert_eq!(snap.unread_providers, vec!["gemini"]);
}

#[tokio::test]
async fn http_quota_source_parses_v1_accounts() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "version": 1,
            "accounts": [{
                "id": "primary",
                "label": "My coding plan",
                "windows": [{
                    "id": "monthly",
                    "kind": "monthly",
                    "label": "Monthly budget",
                    "usedPercent": 35.0,
                    "resetsAt": "2026-12-01T00:00:00Z"
                }]
            }]
        })
        .to_string(),
    );
    let mut src = source(UsageProviderKind::Http);
    src.endpoint = Some("https://quota.example/v1/usage".to_owned());
    let snap = providers::poll_source(&host, &src, NOW).await;
    assert!(snap.error.is_none());
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].label, "My coding plan");
    assert_eq!(snap.accounts[0].windows[0].used_percent, 35.0);
}
