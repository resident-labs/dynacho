use nacho_contracts::{services, topics};
use serde_json::json;

use crate::host::{Gate, Host, HostError};
use crate::manifest::{
    DISABLED_IDLE_CHECK_SECS, FAILED_RECHECK_DELAY_SECS, ID, META_RECHECK_KEY, NAMESPACE,
    POLL_TIMER_ID, SETTINGS_KEY, SNAPSHOT_KEY_PREFIX, SOURCE_KEY_PREFIX, TOPIC_POLL,
    TOPIC_REFRESH_REQUESTED,
};
use crate::model::{
    UsageAccountSnapshot, UsageSettings, UsageSourceConfig, UsageSourceMode, UsageSourceSnapshot,
    UsageUnavailableReason,
};
use crate::providers;
use crate::store;

pub(crate) async fn load_settings<H: Host>(host: &H) -> Result<UsageSettings, HostError> {
    Ok(store::get(host, NAMESPACE, SETTINGS_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn schedule_next<H: Host>(host: &H, recheck_pending: bool) {
    let settings = load_settings(host).await.unwrap_or_default();
    let interval_secs = settings.effective_interval_secs();
    let delay_secs = if interval_secs == 0 {
        DISABLED_IDLE_CHECK_SECS
    } else if recheck_pending {
        FAILED_RECHECK_DELAY_SECS
    } else {
        interval_secs
    };
    let _ = host
        .call(
            services::TIMER,
            "schedule",
            json!({
                "id": POLL_TIMER_ID,
                "delay_ms": delay_secs.saturating_mul(1000),
                "topic": TOPIC_POLL,
                "payload": {},
                "owner_plugin_id": ID,
            }),
        )
        .await;
}

pub(crate) async fn cancel_timer<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TIMER,
            "cancel",
            json!({ "id": POLL_TIMER_ID, "owner_plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn on_event<H: Host>(host: &H, gate: &Gate, topic: &str) {
    if topic != TOPIC_POLL {
        return;
    }
    let settings = load_settings(host).await.unwrap_or_default();
    if settings.effective_interval_secs() == 0 {
        schedule_next(host, false).await;
        return;
    }
    let recheck_pending = poll_all(host, gate, None).await.unwrap_or(false);
    schedule_next(host, recheck_pending).await;
}

pub(crate) async fn emit_refresh_requested<H: Host>(
    host: &H,
    source_id: Option<&str>,
    force: bool,
) {
    let _ = host
        .emit(
            TOPIC_REFRESH_REQUESTED,
            json!({
                "source_id": source_id,
                "force": force,
                "plugin_id": ID,
            }),
        )
        .await;
}

pub(crate) async fn poll_all<H: Host>(
    host: &H,
    gate: &Gate,
    only_source_id: Option<&str>,
) -> Result<bool, HostError> {
    emit_refresh_requested(host, only_source_id, false).await;
    let (changed, any_failed_over_good, auth_failed_ids) =
        poll_sources_locked(host, gate, only_source_id).await?;
    for source_id in auth_failed_ids {
        emit_refresh_requested(host, Some(&source_id), true).await;
    }
    if changed {
        emit_ui_updated(host).await;
    }
    Ok(any_failed_over_good)
}

async fn poll_sources_locked<H: Host>(
    host: &H,
    gate: &Gate,
    only_source_id: Option<&str>,
) -> Result<(bool, bool, Vec<String>), HostError> {
    let _guard = gate.hold().await;
    let sources: Vec<(String, UsageSourceConfig)> =
        store::list(host, NAMESPACE, SOURCE_KEY_PREFIX).await?;
    let now_secs = host.now_secs();
    let mut changed = false;
    let mut any_failed_over_good = false;
    let mut auth_failed_ids = Vec::new();
    for (_, source) in sources {
        if !source.enabled || source.mode == UsageSourceMode::Push {
            continue;
        }
        if let Some(target) = only_source_id
            && source.id != target
        {
            continue;
        }
        let snap_key = snapshot_key(&source.id);
        let previous: Option<UsageSourceSnapshot> = store::get(host, NAMESPACE, &snap_key).await?;
        let polled = providers::poll_source(host, &source, now_secs).await;
        if snapshot_has_http_401(&polled) {
            auth_failed_ids.push(source.id.clone());
        }
        let (merged, failed_over_good) = merge_with_previous(previous.as_ref(), polled);
        if failed_over_good {
            any_failed_over_good = true;
        }
        if previous.as_ref() != Some(&merged) {
            store::put(host, NAMESPACE, &snap_key, &merged).await?;
            changed = true;
        }
    }
    let _ = store::put(host, NAMESPACE, META_RECHECK_KEY, &any_failed_over_good).await;
    Ok((changed, any_failed_over_good, auth_failed_ids))
}

fn snapshot_has_http_401(snapshot: &UsageSourceSnapshot) -> bool {
    snapshot.accounts.iter().any(|acct| {
        acct.unavailable
            .as_ref()
            .and_then(|u| u.message.as_deref())
            .is_some_and(|msg| msg.contains("HTTP 401"))
    })
}

pub(crate) async fn record_snapshot<H: Host>(
    host: &H,
    gate: &Gate,
    mut snapshot: UsageSourceSnapshot,
) -> Result<(), HostError> {
    snapshot.source_id = snapshot.source_id.trim().to_owned();
    if snapshot.source_id.is_empty() {
        return Err(HostError::new("invalid_snapshot", "source_id is required"));
    }
    let snap_key = snapshot_key(&snapshot.source_id);
    let changed = {
        let _guard = gate.hold().await;
        let previous: Option<UsageSourceSnapshot> = store::get(host, NAMESPACE, &snap_key).await?;
        let (merged, _) = merge_with_previous(previous.as_ref(), snapshot);
        if previous.as_ref() != Some(&merged) {
            store::put(host, NAMESPACE, &snap_key, &merged).await?;
            true
        } else {
            false
        }
    };
    if changed {
        emit_ui_updated(host).await;
    }
    Ok(())
}

pub(crate) async fn emit_ui_updated<H: Host>(host: &H) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "model_usage.updated", "plugin_id": ID }),
        )
        .await;
}

pub(crate) fn source_key(id: &str) -> String {
    format!("{SOURCE_KEY_PREFIX}{id}")
}

pub(crate) fn snapshot_key(id: &str) -> String {
    format!("{SNAPSHOT_KEY_PREFIX}{id}")
}

pub(crate) fn merge_with_previous(
    previous: Option<&UsageSourceSnapshot>,
    mut next: UsageSourceSnapshot,
) -> (UsageSourceSnapshot, bool) {
    let Some(prev) = previous else {
        return (next, false);
    };
    let mut failed_over_good = false;
    if next.error.is_some() && next.accounts.is_empty() && !prev.accounts.is_empty() {
        let kept: Vec<UsageAccountSnapshot> = prev
            .accounts
            .iter()
            .filter(|a| !a.windows.is_empty())
            .cloned()
            .collect();
        if !kept.is_empty() {
            next.accounts = kept;
            failed_over_good = true;
            return (next, failed_over_good);
        }
    }
    for account in &mut next.accounts {
        let is_probe_failed = account
            .unavailable
            .as_ref()
            .is_some_and(|u| u.reason == UsageUnavailableReason::ProbeFailed);
        if !is_probe_failed {
            continue;
        }
        if let Some(last) = prev.accounts.iter().find(|c| {
            c.id == account.id && c.provider == account.provider && !c.windows.is_empty()
        }) {
            let failure = account.unavailable.clone();
            account.windows = last.windows.clone();
            account.plan = account.plan.clone().or_else(|| last.plan.clone());
            account.checked_at = last.checked_at;
            account.unavailable = failure;
            failed_over_good = true;
        }
    }
    (next, failed_over_good)
}
