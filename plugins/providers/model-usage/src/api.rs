use nacho_contracts::ui::UiActionReq;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::home_card;
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::manifest::{
    META_RECHECK_KEY, NAMESPACE, SERVICE, SETTINGS_KEY, SNAPSHOT_KEY_PREFIX, SOURCE_KEY_PREFIX,
};
use crate::model::{
    PollingPreset, UsageSettings, UsageSourceConfig, UsageSourceSnapshot, UsageSourceSummary,
};
use crate::poller;
use crate::settings::{self, SettingsUi};
use crate::store;
use crate::tools;

#[derive(Debug, Deserialize)]
struct SourceIdReq {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct RefreshReq {
    #[serde(default)]
    source_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

#[derive(Debug, Serialize)]
struct ListSourcesRes {
    sources: Vec<UsageSourceSummary>,
}

#[derive(Debug, Serialize)]
struct SnapshotRes {
    sources: Vec<UsageSourceSnapshot>,
    settings: UsageSettings,
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    home_card::register(host).await;
    settings::register(host).await;
    tools::register(host).await;
    let recheck: bool = store::get(host, NAMESPACE, META_RECHECK_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
    poller::schedule_next(host, recheck).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    poller::cancel_timer(host).await;
    tools::unregister(host).await;
    home_card::unregister(host).await;
    Ok(())
}

#[derive(Default)]
pub(crate) struct AppState {
    pub gate: Gate,
    pub ui: SettingsUi,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    state: &AppState,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let gate = &state.gate;
    let ui = &state.ui;
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        "add_source" => upsert_source(host, gate, decode(input)?, false).await,
        "update_source" => upsert_source(host, gate, decode(input)?, true).await,
        "remove_source" => remove_source(host, gate, decode(input)?).await,
        "list_sources" => list_sources(host).await,
        "get_snapshot" => get_snapshot(host).await,
        "report_snapshot" => report_snapshot(host, gate, decode(input)?).await,
        "refresh" => refresh(host, gate, input).await,
        "get_settings" => encode(&poller::load_settings(host).await?),
        "set_settings" => set_settings(host, gate, decode(input)?).await,
        "invoke_tool" => encode(&tools::invoke(host, gate, decode(input)?).await?),
        "render_ui" => render_ui(host, ui, decode(input)?).await,
        "ui_action" => ui_action(host, gate, ui, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

pub(crate) async fn upsert_source<H: Host>(
    host: &H,
    gate: &Gate,
    mut source: UsageSourceConfig,
    preserve_secrets: bool,
) -> Result<Value, HostError> {
    source.id = source.id.trim().to_owned();
    source.label = source.label.trim().to_owned();
    if source.id.is_empty() {
        return Err(HostError::new("invalid_source", "source id is required"));
    }
    if source.label.is_empty() {
        source.label = source.kind.display_name().to_owned();
    }
    {
        let _guard = gate.hold().await;
        let key = poller::source_key(&source.id);
        if preserve_secrets
            && (source.token.is_none() || source.api_key.is_none())
            && let Some(existing) = store::get::<H, UsageSourceConfig>(host, NAMESPACE, &key).await?
        {
            if source.token.is_none() {
                source.token = existing.token;
            }
            if source.api_key.is_none() {
                source.api_key = existing.api_key;
            }
        }
        store::put(host, NAMESPACE, &key, &source).await?;
        if !source.enabled {
            store::delete(host, NAMESPACE, &poller::snapshot_key(&source.id)).await?;
        }
    }
    let summary = UsageSourceSummary::from(&source);
    poller::emit_ui_updated(host).await;
    encode(&summary)
}

async fn remove_source<H: Host>(
    host: &H,
    gate: &Gate,
    req: SourceIdReq,
) -> Result<Value, HostError> {
    remove_source_by_id(host, gate, &req.id).await
}

pub(crate) async fn remove_source_by_id<H: Host>(
    host: &H,
    gate: &Gate,
    raw_id: &str,
) -> Result<Value, HostError> {
    let id = raw_id.trim();
    if id.is_empty() {
        return Err(HostError::new("invalid_source", "source id is required"));
    }
    {
        let _guard = gate.hold().await;
        store::delete(host, NAMESPACE, &poller::source_key(id)).await?;
        store::delete(host, NAMESPACE, &poller::snapshot_key(id)).await?;
    }
    poller::emit_ui_updated(host).await;
    Ok(json!({ "ok": true }))
}

pub(crate) async fn list_sources<H: Host>(host: &H) -> Result<Value, HostError> {
    let mut rows: Vec<UsageSourceSummary> =
        store::list::<H, UsageSourceConfig>(host, NAMESPACE, SOURCE_KEY_PREFIX)
            .await?
            .into_iter()
            .map(|(_, cfg)| UsageSourceSummary::from(&cfg))
            .collect();
    rows.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.label.cmp(&b.label)));
    encode(&ListSourcesRes { sources: rows })
}

pub(crate) async fn get_snapshot<H: Host>(host: &H) -> Result<Value, HostError> {
    let sources = load_sorted_snapshots(host).await?;
    let settings = poller::load_settings(host).await?;
    encode(&SnapshotRes { sources, settings })
}

async fn report_snapshot<H: Host>(
    host: &H,
    gate: &Gate,
    snapshot: UsageSourceSnapshot,
) -> Result<Value, HostError> {
    poller::record_snapshot(host, gate, snapshot).await?;
    Ok(json!({ "ok": true }))
}

pub(crate) async fn refresh<H: Host>(
    host: &H,
    gate: &Gate,
    input: Value,
) -> Result<Value, HostError> {
    let req: RefreshReq = if input.is_null() {
        RefreshReq::default()
    } else {
        decode(input)?
    };
    let recheck = poller::poll_all(host, gate, req.source_id.as_deref()).await?;
    poller::schedule_next(host, recheck).await;
    get_snapshot(host).await
}

pub(crate) async fn set_settings<H: Host>(
    host: &H,
    gate: &Gate,
    mut settings: UsageSettings,
) -> Result<Value, HostError> {
    if settings.preset != PollingPreset::Custom {
        settings.poll_interval_secs = settings.effective_interval_secs();
    }
    {
        let _guard = gate.hold().await;
        store::put(host, NAMESPACE, SETTINGS_KEY, &settings).await?;
    }
    poller::schedule_next(host, false).await;
    encode(&settings)
}

async fn render_ui<H: Host>(
    host: &H,
    ui: &SettingsUi,
    req: RenderSlotReq,
) -> Result<Value, HostError> {
    if req.slot == settings::SLOT_SETTINGS {
        return encode(&settings::render_surface(host, ui).await?);
    }
    if req.slot != home_card::SLOT_HOME {
        return Err(HostError::new(
            "unknown_slot",
            "unsupported UI slot for dyna.model-usage",
        ));
    }
    let snapshots = load_sorted_snapshots(host).await?;
    let source_count = store::list::<H, UsageSourceConfig>(host, NAMESPACE, SOURCE_KEY_PREFIX)
        .await?
        .into_iter()
        .filter(|(_, cfg)| cfg.enabled)
        .count();
    encode(&home_card::render_surface(
        &snapshots,
        source_count,
        host.now_secs(),
    ))
}

async fn ui_action<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
    req: UiActionReq,
) -> Result<Value, HostError> {
    if settings::handles(&req.action_id) {
        return encode(&settings::handle_action(host, gate, ui, req).await);
    }
    match req.action_id.as_str() {
        home_card::ACTION_REFRESH => {
            let recheck = poller::poll_all(host, gate, None).await?;
            poller::schedule_next(host, recheck).await;
            encode(&home_card::action_ok(true, None))
        }
        other => encode(&home_card::action_ok(
            false,
            Some(format!("unsupported action {other}")),
        )),
    }
}

pub(crate) async fn load_sorted_snapshots<H: Host>(
    host: &H,
) -> Result<Vec<UsageSourceSnapshot>, HostError> {
    let mut snapshots: Vec<UsageSourceSnapshot> =
        store::list::<H, UsageSourceSnapshot>(host, NAMESPACE, SNAPSHOT_KEY_PREFIX)
            .await?
            .into_iter()
            .map(|(_, snap)| snap)
            .collect();
    snapshots.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.source_id.cmp(&b.source_id))
    });
    Ok(snapshots)
}
