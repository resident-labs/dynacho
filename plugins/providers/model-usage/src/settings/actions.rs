use std::collections::BTreeMap;

use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host};
use crate::manifest::{NAMESPACE, SOURCE_KEY_PREFIX};
use crate::model::{
    PollingPreset, UsageProviderKind, UsageSettings, UsageSourceConfig, UsageSourceMode,
    is_account_source,
};
use crate::poller;
use crate::providers::is_http_url;
use crate::store;

use super::{
    ACTION_ADD_CANCEL, ACTION_ADD_OPEN, ACTION_ADD_SUBMIT, ACTION_REFRESH, ACTION_REMOVE,
    ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP, ACTION_SET_PRESET, ACTION_TOGGLE, SettingsUi, field_id,
    outcome,
};

#[derive(Deserialize)]
struct PresetPayload {
    preset: PollingPreset,
}

#[derive(Deserialize)]
struct SourceIdPayload {
    id: String,
}

#[derive(Deserialize)]
struct AddOpenPayload {
    kind: UsageProviderKind,
}

#[derive(Default, Deserialize)]
struct AddSubmitPayload {
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

pub(crate) async fn handle<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
    req: UiActionReq,
) -> UiActionRes {
    let result = apply(host, gate, ui, &req.action_id, req.payload).await;
    match result {
        Ok(notice) => {
            ui.update(|state| {
                state.error = None;
                state.notice = notice;
            });
            poller::emit_ui_updated(host).await;
            outcome(true, None)
        }
        Err(message) => {
            ui.update(|state| {
                state.error = Some(message.clone());
                state.notice = None;
            });
            poller::emit_ui_updated(host).await;
            outcome(false, Some(message))
        }
    }
}

async fn apply<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
    action_id: &str,
    payload: Value,
) -> Result<Option<String>, String> {
    match action_id {
        ACTION_SET_PRESET => set_preset(host, gate, payload).await,
        ACTION_REFRESH => refresh_all(host, gate).await,
        ACTION_TOGGLE => toggle_source(host, gate, payload).await,
        ACTION_REMOVE_ASK => remove_ask(ui, payload),
        ACTION_REMOVE_KEEP => {
            ui.update(|s| s.removing_id = None);
            Ok(None)
        }
        ACTION_REMOVE => remove_confirmed(host, gate, ui).await,
        ACTION_ADD_OPEN => add_open(ui, payload),
        ACTION_ADD_CANCEL => {
            ui.update(|s| s.adding_kind = None);
            Ok(None)
        }
        ACTION_ADD_SUBMIT => add_submit(host, gate, ui, payload).await,
        other => Err(format!("unsupported action {other}")),
    }
}

async fn set_preset<H: Host>(
    host: &H,
    gate: &Gate,
    payload: Value,
) -> Result<Option<String>, String> {
    let req: PresetPayload = parse(payload)?;
    let settings = UsageSettings {
        preset: req.preset,
        poll_interval_secs: UsageSettings {
            preset: req.preset,
            poll_interval_secs: 0,
        }
        .effective_interval_secs(),
    };
    api::set_settings(host, gate, settings)
        .await
        .map_err(|e| e.message)?;
    Ok(None)
}

async fn refresh_all<H: Host>(host: &H, gate: &Gate) -> Result<Option<String>, String> {
    api::refresh(host, gate, json!({}))
        .await
        .map_err(|e| e.message)?;
    Ok(Some("Usage refreshed.".to_owned()))
}

async fn toggle_source<H: Host>(
    host: &H,
    gate: &Gate,
    payload: Value,
) -> Result<Option<String>, String> {
    let req: SourceIdPayload = parse(payload)?;
    let key = poller::source_key(req.id.trim());
    let Some(mut cfg) = store::get::<H, UsageSourceConfig>(host, NAMESPACE, &key)
        .await
        .map_err(|e| e.message)?
    else {
        return Err("Source no longer exists.".to_owned());
    };
    cfg.enabled = !cfg.enabled;
    api::upsert_source(host, gate, cfg, true)
        .await
        .map_err(|e| e.message)?;
    Ok(None)
}

fn remove_ask(ui: &SettingsUi, payload: Value) -> Result<Option<String>, String> {
    let req: SourceIdPayload = parse(payload)?;
    if is_account_source(&req.id) {
        return Err("Connected account sources are managed in Settings > Accounts.".to_owned());
    }
    ui.update(|s| {
        s.removing_id = Some(req.id);
        s.adding_kind = None;
    });
    Ok(None)
}

async fn remove_confirmed<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
) -> Result<Option<String>, String> {
    let Some(id) = ui.get().removing_id else {
        return Ok(None);
    };
    ui.update(|s| s.removing_id = None);
    if is_account_source(&id) {
        return Err("Connected account sources are managed in Settings > Accounts.".to_owned());
    }
    api::remove_source_by_id(host, gate, &id)
        .await
        .map_err(|e| e.message)?;
    Ok(Some("Source removed.".to_owned()))
}

fn add_open(ui: &SettingsUi, payload: Value) -> Result<Option<String>, String> {
    let req: AddOpenPayload = parse(payload)?;
    ui.update(|s| {
        if s.adding_kind == Some(req.kind) {
            s.adding_kind = None;
        } else {
            s.generation = s.generation.wrapping_add(1);
            s.adding_kind = Some(req.kind);
            s.removing_id = None;
        }
    });
    Ok(None)
}

async fn add_submit<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
    payload: Value,
) -> Result<Option<String>, String> {
    let state = ui.get();
    let Some(kind) = state.adding_kind else {
        return Err("Choose a source type first.".to_owned());
    };
    let req: AddSubmitPayload = parse(payload).unwrap_or_default();
    let generation = state.generation;
    let label = read_field(&req.fields, generation, "label");
    let secret = read_field(&req.fields, generation, "secret");
    let endpoint = read_field(&req.fields, generation, "endpoint");
    let workspace_id = read_field(&req.fields, generation, "workspace_id");
    validate_fields(kind, secret.as_deref(), endpoint.as_deref())?;
    let existing = store::list::<H, UsageSourceConfig>(host, NAMESPACE, SOURCE_KEY_PREFIX)
        .await
        .map_err(|e| e.message)?;
    let display_label = label.unwrap_or_else(|| kind.display_name().to_owned());
    let id = next_source_id(kind, &display_label, &existing);
    let (token, api_key) = split_secret(kind, secret);
    let cfg = UsageSourceConfig {
        id,
        label: display_label,
        kind,
        enabled: true,
        mode: UsageSourceMode::Poll,
        endpoint,
        token,
        api_key,
        workspace_id,
        directory: None,
        plan: None,
    };
    api::upsert_source(host, gate, cfg, false)
        .await
        .map_err(|e| e.message)?;
    ui.update(|s| s.adding_kind = None);
    Ok(Some("Usage source added.".to_owned()))
}

fn validate_fields(
    kind: UsageProviderKind,
    secret: Option<&str>,
    endpoint: Option<&str>,
) -> Result<(), String> {
    if let Some(url) = endpoint
        && !is_http_url(url)
    {
        return Err("Enter a valid http:// or https:// URL.".to_owned());
    }
    match kind {
        UsageProviderKind::CliProxy => {
            if endpoint.is_none() {
                return Err("CLIProxyAPI requires a hub URL.".to_owned());
            }
            if secret.is_none() {
                return Err("CLIProxyAPI requires a management key.".to_owned());
            }
        }
        UsageProviderKind::Http => {
            if endpoint.is_none() {
                return Err("HTTP quota source requires a URL.".to_owned());
            }
        }
        UsageProviderKind::MistralVibe | UsageProviderKind::OpenCodeGo => {
            if secret.is_none() {
                return Err(format!("{} requires an API key.", kind.display_name()));
            }
        }
        UsageProviderKind::Grok
        | UsageProviderKind::Cursor
        | UsageProviderKind::Codex
        | UsageProviderKind::Claude => {
            if secret.is_none() {
                return Err(format!("{} requires a token or key.", kind.display_name()));
            }
        }
        UsageProviderKind::OpenCodeWorkspace => {}
    }
    Ok(())
}

fn split_secret(
    kind: UsageProviderKind,
    secret: Option<String>,
) -> (Option<String>, Option<String>) {
    match kind {
        UsageProviderKind::MistralVibe | UsageProviderKind::OpenCodeGo => (None, secret),
        UsageProviderKind::Cursor => match secret {
            Some(s) if s.starts_with("key_") || !s.contains('.') => (None, Some(s)),
            other => (other, None),
        },
        _ => (secret, None),
    }
}

fn read_field(fields: &BTreeMap<String, String>, generation: u64, name: &str) -> Option<String> {
    fields
        .get(&field_id(generation, name))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn next_source_id(
    kind: UsageProviderKind,
    label: &str,
    existing: &[(String, UsageSourceConfig)],
) -> String {
    let prefix = format!("{kind:?}").to_ascii_lowercase();
    let slug: String = label
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() {
        prefix
    } else {
        format!("{prefix}-{trimmed}")
    };
    if !existing.iter().any(|(_, c)| c.id == base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|(_, c)| c.id == candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, String> {
    serde_json::from_value(payload).map_err(|error| format!("bad action payload: {error}"))
}
