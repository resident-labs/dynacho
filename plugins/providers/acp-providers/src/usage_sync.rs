use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    AccountState, AccountSummary, LIST_ACCOUNTS, ListAccountsReq, ListAccountsRes,
};
use runtime_process::ProcessRuntime;
use serde_json::{Value, json};

use crate::claude::PROVIDER_ID as CLAUDE_PROVIDER_ID;
use crate::claude::usage::{
    ClaudeAccountUsage, ClaudeUsageError, DEFAULT_USAGE_TIMEOUT, fetch_claude_usage,
    resolve_claude_binary,
};
use crate::host::{Host, call_json};
use crate::manifest::ACCOUNTS_SERVICE;
use crate::turn::AgentCliState;
use crate::vibe::PROVIDER_ID as VIBE_PROVIDER_ID;
use crate::vibe::budget::{
    DEFAULT_BUDGET_TIMEOUT, VibeAccountBudget, VibeBudgetError, fetch_vibe_budget,
    resolve_app_server_binary,
};

pub(crate) const MODEL_USAGE_SERVICE: &str = "service.dyna_model_usage";

const VIBE_BINARY_MISSING_MSG: &str =
    "vibe-app-server was not found; install Mistral Vibe CLI or add a Mistral Vibe API key in Settings > Usage.";
const CLAUDE_BINARY_MISSING_MSG: &str =
    "Claude Code CLI was not found; install Claude Code or add a standalone Claude token in Settings > Usage.";
const RUNTIME_UNAVAILABLE_MSG: &str = "agent CLI process runtime is not configured";

pub(crate) struct UsageProbeConfig<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) binary: Option<&'a Path>,
    pub(crate) timeout: Duration,
    pub(crate) runtime: Option<&'a dyn ProcessRuntime>,
}

pub(crate) fn vibe_source_id(account_id: &str) -> String {
    format!("account:{VIBE_PROVIDER_ID}:{account_id}")
}

pub(crate) fn claude_source_id(account_id: &str) -> String {
    format!("account:{CLAUDE_PROVIDER_ID}:{account_id}")
}

pub(crate) async fn sync_all_accounts<H: Host + ?Sized>(state: &AgentCliState, host: &H) {
    sync_all_vibe_accounts(state, host).await;
    sync_all_claude_accounts(state, host).await;
}

pub(crate) async fn sync_account<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    provider_id: &str,
    account_id: &str,
) {
    match provider_id {
        VIBE_PROVIDER_ID => sync_vibe_account(state, host, account_id).await,
        CLAUDE_PROVIDER_ID => sync_claude_account(state, host, account_id).await,
        _ => {}
    }
}

pub(crate) async fn handle_refresh_requested<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    source_id: Option<&str>,
) {
    let Some(target) = source_id.map(str::trim).filter(|s| !s.is_empty()) else {
        sync_all_vibe_accounts(state, host).await;
        sync_all_claude_accounts(state, host).await;
        return;
    };
    let claude_prefix = format!("account:{CLAUDE_PROVIDER_ID}:");
    if let Some(account_id) = target.strip_prefix(&claude_prefix) {
        sync_claude_account(state, host, account_id).await;
        return;
    }
    let vibe_prefix = format!("account:{VIBE_PROVIDER_ID}:");
    if let Some(account_id) = target.strip_prefix(&vibe_prefix) {
        sync_vibe_account(state, host, account_id).await;
    }
}

pub(crate) async fn remove_account<H: Host + ?Sized>(host: &H, account_id: &str) {
    for source_id in [vibe_source_id(account_id), claude_source_id(account_id)] {
        let body = json!({ "id": source_id });
        let _ = host
            .call(MODEL_USAGE_SERVICE, "remove_source", body)
            .await;
    }
}

pub(crate) async fn sync_all_vibe_accounts<H: Host + ?Sized>(state: &AgentCliState, host: &H) {
    let runtime = state.process_runtime();
    for acct in list_provider_accounts(host, VIBE_PROVIDER_ID).await {
        sync_vibe_summary(
            host,
            UsageProbeConfig {
                data_dir: &state.data_dir,
                binary: state.vibe_binary_path(),
                timeout: DEFAULT_BUDGET_TIMEOUT,
                runtime: runtime.as_deref(),
            },
            &acct,
        )
        .await;
    }
}

pub(crate) async fn sync_vibe_account<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    account_id: &str,
) {
    let runtime = state.process_runtime();
    let accounts = list_provider_accounts(host, VIBE_PROVIDER_ID).await;
    if let Some(acct) = accounts.into_iter().find(|a| a.id == account_id) {
        sync_vibe_summary(
            host,
            UsageProbeConfig {
                data_dir: &state.data_dir,
                binary: state.vibe_binary_path(),
                timeout: DEFAULT_BUDGET_TIMEOUT,
                runtime: runtime.as_deref(),
            },
            &acct,
        )
        .await;
    }
}

pub(crate) async fn sync_all_claude_accounts<H: Host + ?Sized>(state: &AgentCliState, host: &H) {
    let runtime = state.process_runtime();
    for acct in list_provider_accounts(host, CLAUDE_PROVIDER_ID).await {
        sync_claude_summary(
            host,
            UsageProbeConfig {
                data_dir: &state.data_dir,
                binary: state.claude_binary_path(),
                timeout: DEFAULT_USAGE_TIMEOUT,
                runtime: runtime.as_deref(),
            },
            &acct,
        )
        .await;
    }
}

pub(crate) async fn sync_claude_account<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    account_id: &str,
) {
    let runtime = state.process_runtime();
    let accounts = list_provider_accounts(host, CLAUDE_PROVIDER_ID).await;
    if let Some(acct) = accounts.into_iter().find(|a| a.id == account_id) {
        sync_claude_summary(
            host,
            UsageProbeConfig {
                data_dir: &state.data_dir,
                binary: state.claude_binary_path(),
                timeout: DEFAULT_USAGE_TIMEOUT,
                runtime: runtime.as_deref(),
            },
            &acct,
        )
        .await;
    }
}

async fn list_provider_accounts<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
) -> Vec<AccountSummary> {
    let req = ListAccountsReq {
        provider_id: Some(provider_id.to_owned()),
    };
    call_json::<_, _, ListAccountsRes>(host, ACCOUNTS_SERVICE, LIST_ACCOUNTS, &req)
        .await
        .map(|r| r.accounts)
        .unwrap_or_default()
}

pub(crate) async fn sync_claude_summary<H: Host + ?Sized>(
    host: &H,
    config: UsageProbeConfig<'_>,
    acct: &AccountSummary,
) {
    let source_id = claude_source_id(&acct.id);
    let enabled = acct.state == AccountState::Active;
    let source_body = json!({
        "id": source_id,
        "label": acct.label,
        "kind": "claude",
        "enabled": enabled,
        "mode": "push",
    });
    if host
        .call(MODEL_USAGE_SERVICE, "update_source", source_body)
        .await
        .is_err()
    {
        return;
    }
    if !enabled {
        return;
    }
    let account_dir = config
        .data_dir
        .join(CLAUDE_PROVIDER_ID)
        .join("accounts")
        .join(&acct.id);
    let outcome = match (resolve_claude_binary(config.binary), config.runtime) {
        (None, _) => Err(ClaudeUsageError::Unsupported(
            CLAUDE_BINARY_MISSING_MSG.to_owned(),
        )),
        (Some(_), None) => Err(ClaudeUsageError::ProbeFailed(
            RUNTIME_UNAVAILABLE_MSG.to_owned(),
        )),
        (Some(bin), Some(runtime)) => {
            fetch_claude_usage(runtime, &bin, &account_dir, config.timeout).await
        }
    };
    let now_secs = now_unix_secs();
    let snapshot_body = build_claude_snapshot_body(&source_id, acct, now_secs, outcome);
    let _ = host
        .call(MODEL_USAGE_SERVICE, "report_snapshot", snapshot_body)
        .await;
}

pub(crate) async fn sync_vibe_summary<H: Host + ?Sized>(
    host: &H,
    config: UsageProbeConfig<'_>,
    acct: &AccountSummary,
) {
    let source_id = vibe_source_id(&acct.id);
    let enabled = acct.state == AccountState::Active;
    let source_body = json!({
        "id": source_id,
        "label": acct.label,
        "kind": "mistral_vibe",
        "enabled": enabled,
        "mode": "push",
    });
    if host
        .call(MODEL_USAGE_SERVICE, "update_source", source_body)
        .await
        .is_err()
    {
        return;
    }
    if !enabled {
        return;
    }
    let account_dir = config
        .data_dir
        .join(VIBE_PROVIDER_ID)
        .join("accounts")
        .join(&acct.id);
    let outcome = match (resolve_app_server_binary(config.binary), config.runtime) {
        (None, _) => Err(VibeBudgetError::Unsupported(
            VIBE_BINARY_MISSING_MSG.to_owned(),
        )),
        (Some(_), None) => Err(VibeBudgetError::ProbeFailed(
            RUNTIME_UNAVAILABLE_MSG.to_owned(),
        )),
        (Some(bin), Some(runtime)) => {
            fetch_vibe_budget(runtime, &bin, &account_dir, config.timeout).await
        }
    };
    let now_secs = now_unix_secs();
    let snapshot_body = build_vibe_snapshot_body(&source_id, acct, now_secs, outcome);
    let _ = host
        .call(MODEL_USAGE_SERVICE, "report_snapshot", snapshot_body)
        .await;
}

fn build_claude_snapshot_body(
    source_id: &str,
    acct: &AccountSummary,
    now_secs: i64,
    outcome: Result<ClaudeAccountUsage, ClaudeUsageError>,
) -> Value {
    let email = (!acct.identity.trim().is_empty()).then(|| acct.identity.clone());
    let account_json = match outcome {
        Ok(usage) => {
            let windows: Vec<Value> = usage
                .windows
                .into_iter()
                .map(|w| {
                    json!({
                        "id": w.id,
                        "kind": w.kind,
                        "label": w.label,
                        "used_percent": w.used_percent,
                        "resets_at": w.resets_at,
                        "window_duration_mins": w.window_duration_mins,
                        "model_ids": [],
                    })
                })
                .collect();
            json!({
                "id": source_id,
                "label": acct.label,
                "provider": "claude",
                "plan": usage.plan,
                "email": email,
                "checked_at": now_secs,
                "windows": windows,
                "zero_spend_cap": usage.zero_spend_cap,
                "unavailable": null,
            })
        }
        Err(err) => json!({
            "id": source_id,
            "label": acct.label,
            "provider": "claude",
            "email": email,
            "checked_at": now_secs,
            "windows": [],
            "zero_spend_cap": false,
            "unavailable": {
                "reason": err.reason(),
                "message": err.message(),
            },
        }),
    };
    json!({
        "source_id": source_id,
        "label": acct.label,
        "kind": "claude",
        "checked_at": now_secs,
        "accounts": [account_json],
    })
}

fn build_vibe_snapshot_body(
    source_id: &str,
    acct: &AccountSummary,
    now_secs: i64,
    outcome: Result<VibeAccountBudget, VibeBudgetError>,
) -> Value {
    let email = (!acct.identity.trim().is_empty()).then(|| acct.identity.clone());
    let account_json = match outcome {
        Ok(budget) => json!({
            "id": source_id,
            "label": acct.label,
            "provider": "mistral_vibe",
            "plan": budget.plan,
            "email": email,
            "checked_at": now_secs,
            "windows": [{
                "id": "vibe_budget",
                "kind": "monthly",
                "label": "Vibe budget",
                "used_percent": budget.used_percent,
                "resets_at": budget.resets_at,
                "window_duration_mins": null,
                "model_ids": [],
            }],
            "zero_spend_cap": false,
            "unavailable": null,
        }),
        Err(err) => json!({
            "id": source_id,
            "label": acct.label,
            "provider": "mistral_vibe",
            "email": email,
            "checked_at": now_secs,
            "windows": [],
            "zero_spend_cap": false,
            "unavailable": {
                "reason": err.reason(),
                "message": err.message(),
            },
        }),
    };
    json!({
        "source_id": source_id,
        "label": acct.label,
        "kind": "mistral_vibe",
        "checked_at": now_secs,
        "accounts": [account_json],
    })
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}
