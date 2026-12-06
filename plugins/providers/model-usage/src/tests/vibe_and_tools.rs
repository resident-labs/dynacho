use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::json;

use crate::api::{self, AppState};
use crate::manifest::SERVICE;
use crate::model::{
    PollingPreset, UsageProviderKind, UsageSettings, UsageSourceConfig, UsageSourceMode,
    UsageUnavailableReason, UsageWindowKind,
};
use crate::providers;
use crate::tests::MockHost;
use crate::tools::TOOL_NAME;

const NOW: i64 = 1_791_291_600;

fn vibe_source(api_key: Option<&str>) -> UsageSourceConfig {
    UsageSourceConfig {
        id: "vibe-1".to_owned(),
        label: "Mistral Vibe 1".to_owned(),
        kind: UsageProviderKind::MistralVibe,
        enabled: true,
        mode: UsageSourceMode::Poll,
        endpoint: None,
        token: None,
        api_key: api_key.map(str::to_owned),
        workspace_id: None,
        directory: None,
        plan: None,
    }
}

#[tokio::test]
async fn mistral_vibe_polls_budget_and_subscription() {
    let host = MockHost::new(NOW);
    host.push_http(
        200,
        json!({
            "vibe_budget": {
                "usage_percentage": 37.5,
                "initial_budget": 100.0,
                "reset_at": "2026-11-01T00:00:00Z",
                "payg_enabled": false
            }
        })
        .to_string(),
    );
    host.push_http(
        200,
        json!({
            "plan_name": "Pro",
            "vibe_payg_enabled": false
        })
        .to_string(),
    );
    let snap = providers::poll_source(&host, &vibe_source(Some("mistral-secret")), NOW).await;
    assert!(snap.error.is_none());
    assert_eq!(snap.accounts.len(), 1);
    let acct = &snap.accounts[0];
    assert_eq!(acct.provider, UsageProviderKind::MistralVibe);
    assert_eq!(acct.plan.as_deref(), Some("Pro"));
    assert_eq!(acct.windows.len(), 1);
    assert_eq!(acct.windows[0].id, "vibe_budget");
    assert_eq!(acct.windows[0].kind, UsageWindowKind::Monthly);
    assert_eq!(acct.windows[0].used_percent, 37.5);
    assert!(acct.windows[0].resets_at.is_some());

    let reqs = host.http_requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].url, "https://api.mistral.ai/v1/billing/budget");
    assert_eq!(
        reqs[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer mistral-secret")
    );
    assert_eq!(reqs[1].url, "https://api.mistral.ai/v1/billing/subscription");
}

#[tokio::test]
async fn mistral_vibe_403_surfaces_clean_unavailable_without_hard_error() {
    let host = MockHost::new(NOW);
    host.push_http(403, json!({ "detail": "forbidden" }).to_string());
    let snap = providers::poll_source(&host, &vibe_source(Some("mistral-secret")), NOW).await;
    assert!(snap.error.is_none());
    assert_eq!(snap.accounts.len(), 1);
    let unavail = snap.accounts[0].unavailable.as_ref().unwrap();
    assert_eq!(unavail.reason, UsageUnavailableReason::Unsupported);
    assert!(
        unavail
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("see_org_inference_usage")
    );
}

#[tokio::test]
async fn push_source_is_skipped_by_poller_and_updated_via_report_snapshot() {
    let host = MockHost::new(NOW);
    let state = AppState::default();
    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "add_source",
        json!({
            "id": "account:mistral-vibe:vibe_1",
            "label": "Mistral Vibe 1",
            "kind": "mistral_vibe",
            "enabled": true,
            "mode": "push"
        }),
    )
    .await
    .unwrap();
    let _ = api::dispatch(
        &host,
        &state,
        SERVICE,
        "report_snapshot",
        json!({
            "source_id": "account:mistral-vibe:vibe_1",
            "label": "Mistral Vibe 1",
            "kind": "mistral_vibe",
            "checked_at": NOW,
            "accounts": [{
                "id": "account:mistral-vibe:vibe_1",
                "label": "Mistral Vibe 1",
                "provider": "mistral_vibe",
                "checked_at": NOW,
                "windows": [{
                    "id": "vibe_budget",
                    "kind": "monthly",
                    "label": "Vibe budget",
                    "used_percent": 15.0
                }]
            }]
        }),
    )
    .await
    .unwrap();
    let refreshed = api::dispatch(&host, &state, SERVICE, "refresh", json!({}))
        .await
        .unwrap();
    assert!(host.http_requests.lock().unwrap().is_empty());
    assert_eq!(refreshed["sources"].as_array().unwrap().len(), 1);
    assert_eq!(
        refreshed["sources"][0]["accounts"][0]["windows"][0]["used_percent"],
        15.0
    );
}

#[tokio::test]
async fn model_usage_tool_manages_sources_settings_and_preserves_secrets() {
    let host = MockHost::new(NOW);
    let state = AppState::default();
    api::mount(&host).await.unwrap();
    assert!(
        host.tool_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, v)| m == "register_tool" && v["def"]["name"] == TOOL_NAME)
    );

    let add_res = invoke_tool(
        &host,
        &state,
        json!({
            "action": "add_source",
            "source": {
                "id": "vibe-key",
                "label": "Work Vibe",
                "kind": "mistral_vibe",
                "api_key": "secret-123"
            }
        }),
    )
    .await;
    assert!(add_res.ok, "{}", add_res.output);

    let update_res = invoke_tool(
        &host,
        &state,
        json!({
            "action": "update_source",
            "source": {
                "id": "vibe-key",
                "label": "Work Vibe Renamed",
                "kind": "mistral_vibe",
                "enabled": true
            }
        }),
    )
    .await;
    assert!(update_res.ok, "{}", update_res.output);
    let parsed_update: serde_json::Value = serde_json::from_str(&update_res.output).unwrap();
    assert_eq!(parsed_update["has_credentials"], true);

    let set_res = invoke_tool(
        &host,
        &state,
        json!({
            "action": "set_settings",
            "preset": "manual"
        }),
    )
    .await;
    assert!(set_res.ok);
    let settings: UsageSettings = serde_json::from_str(&set_res.output).unwrap();
    assert_eq!(settings.preset, PollingPreset::Manual);
    assert_eq!(settings.effective_interval_secs(), 0);

    let remove_res = invoke_tool(
        &host,
        &state,
        json!({
            "action": "remove_source",
            "id": "vibe-key"
        }),
    )
    .await;
    assert!(remove_res.ok);

    let list_res = invoke_tool(&host, &state, json!({ "action": "list_sources" })).await;
    assert!(list_res.ok);
    let listed: serde_json::Value = serde_json::from_str(&list_res.output).unwrap();
    assert!(listed["sources"].as_array().unwrap().is_empty());
}

async fn invoke_tool(
    host: &MockHost,
    state: &AppState,
    arguments: serde_json::Value,
) -> InvokeToolRes {
    let req = InvokeToolReq {
        session_id: "ses_test".to_owned(),
        tool_name: TOOL_NAME.to_owned(),
        arguments,
        parent_call_id: None,
    };
    let out = api::dispatch(
        host,
        state,
        SERVICE,
        "invoke_tool",
        serde_json::to_value(req).unwrap(),
    )
    .await
    .unwrap();
    serde_json::from_value(out).unwrap()
}
