use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::Host;
use crate::model::{
    UsageAccountSnapshot, UsageProviderKind, UsageSourceConfig, UsageSourceSnapshot,
    UsageUnavailable, UsageUnavailableReason, UsageWindow, UsageWindowKind,
};
use crate::providers::{send_http, single_error, trimmed_secret};
use crate::time_parse::{clamp_percent, parse_number, parse_timestamp_secs};

pub const MISTRAL_API_BASE: &str = "https://api.mistral.ai/v1";

pub(crate) fn headers_for(api_key: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    headers
}

pub(crate) async fn poll<H: Host>(
    host: &H,
    source: &UsageSourceConfig,
    now_secs: i64,
) -> UsageSourceSnapshot {
    let Some(api_key) = trimmed_secret(source.api_key.as_deref().or(source.token.as_deref()))
    else {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::Unsupported,
            "Mistral Vibe API key is not configured.",
        );
    };
    let base = source
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(MISTRAL_API_BASE)
        .trim_end_matches('/');
    let budget_url = format!("{base}/billing/budget");
    let resp = match send_http(host, "GET", budget_url, headers_for(api_key), None).await {
        Ok(resp) => resp,
        Err(_) => {
            return single_error(
                source,
                now_secs,
                UsageUnavailableReason::ProbeFailed,
                "Could not reach Mistral Vibe billing endpoint.",
            );
        }
    };
    if resp.status == 403 {
        return permission_unavailable(source, now_secs);
    }
    if !(200..300).contains(&resp.status) {
        return single_error(
            source,
            now_secs,
            UsageUnavailableReason::ProbeFailed,
            &format!("Mistral Vibe returned HTTP {}.", resp.status),
        );
    }
    let subscription_plan = fetch_subscription_plan(host, base, api_key).await;
    let plan = subscription_plan.or_else(|| source.plan.clone());
    match parse_mistral_vibe_budget(&resp.body, source.id.clone(), source.label.clone(), plan, now_secs) {
        Ok(account) => UsageSourceSnapshot {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: UsageProviderKind::MistralVibe,
            checked_at: now_secs,
            accounts: vec![account],
            unread_providers: Vec::new(),
            error: None,
        },
        Err(msg) => single_error(source, now_secs, UsageUnavailableReason::ProbeFailed, &msg),
    }
}

async fn fetch_subscription_plan<H: Host>(
    host: &H,
    base: &str,
    api_key: &str,
) -> Option<String> {
    let url = format!("{base}/billing/subscription");
    let resp = send_http(host, "GET", url, headers_for(api_key), None)
        .await
        .ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let root: Value = serde_json::from_str(&resp.body).ok()?;
    root.get("plan_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse_mistral_vibe_budget(
    body: &str,
    account_id: String,
    label: String,
    plan: Option<String>,
    now_secs: i64,
) -> Result<UsageAccountSnapshot, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|_| "Invalid Mistral Vibe billing JSON.")?;
    let budget = root
        .get("vibe_budget")
        .and_then(Value::as_object)
        .ok_or("Missing vibe_budget in Mistral Vibe billing response.")?;
    let mut windows = Vec::new();
    if let Some(used) = parse_number(budget.get("usage_percentage")) {
        windows.push(UsageWindow {
            id: "vibe_budget".to_owned(),
            kind: UsageWindowKind::Monthly,
            label: "Vibe budget".to_owned(),
            used_percent: clamp_percent(used),
            resets_at: parse_timestamp_secs(budget.get("reset_at")),
            window_duration_mins: None,
            model_ids: Vec::new(),
        });
    }
    Ok(UsageAccountSnapshot {
        id: account_id,
        label,
        provider: UsageProviderKind::MistralVibe,
        plan,
        email: None,
        checked_at: now_secs,
        windows,
        zero_spend_cap: false,
        unavailable: None,
    })
}

fn permission_unavailable(source: &UsageSourceConfig, now_secs: i64) -> UsageSourceSnapshot {
    let message =
        "Org member lacks see_org_inference_usage permission to read Mistral Vibe budget.";
    UsageSourceSnapshot {
        source_id: source.id.clone(),
        label: source.label.clone(),
        kind: UsageProviderKind::MistralVibe,
        checked_at: now_secs,
        accounts: vec![UsageAccountSnapshot::unavailable(
            source.id.clone(),
            source.label.clone(),
            UsageProviderKind::MistralVibe,
            now_secs,
            UsageUnavailable {
                reason: UsageUnavailableReason::Unsupported,
                message: Some(message.to_owned()),
            },
        )],
        unread_providers: Vec::new(),
        error: None,
    }
}
