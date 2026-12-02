mod actions;
mod form;
mod view;

use std::sync::Mutex;

use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use serde_json::{Value, json};

use crate::host::{Gate, Host, HostError};
use crate::manifest::{ID, NAMESPACE, SERVICE, SOURCE_KEY_PREFIX, UI_SHELL};
use crate::model::{UsageProviderKind, UsageSourceConfig};
use crate::poller;
use crate::store;

pub(crate) const SLOT_SETTINGS: &str = "settings:dyna-model-usage";
const SECTION_ID: &str = "usage";
const SECTION_ORDER: i32 = 5;
const SETTINGS_PROVIDER_ID: &str = "dyna.model-usage.settings";

pub(crate) const ACTION_SET_PRESET: &str = "model_usage.set_preset";
pub(crate) const ACTION_REFRESH: &str = "model_usage.settings_refresh";
pub(crate) const ACTION_TOGGLE: &str = "model_usage.toggle_source";
pub(crate) const ACTION_REMOVE_ASK: &str = "model_usage.remove_ask";
pub(crate) const ACTION_REMOVE_KEEP: &str = "model_usage.remove_keep";
pub(crate) const ACTION_REMOVE: &str = "model_usage.remove_source";
pub(crate) const ACTION_ADD_OPEN: &str = "model_usage.add_open";
pub(crate) const ACTION_ADD_CANCEL: &str = "model_usage.add_cancel";
pub(crate) const ACTION_ADD_SUBMIT: &str = "model_usage.add_submit";

#[derive(Debug, Clone, Default)]
pub(crate) struct UiState {
    pub adding_kind: Option<UsageProviderKind>,
    pub removing_id: Option<String>,
    pub generation: u64,
    pub error: Option<String>,
    pub notice: Option<String>,
}

#[derive(Default)]
pub(crate) struct SettingsUi(Mutex<UiState>);

impl SettingsUi {
    pub(crate) fn get(&self) -> UiState {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn update(&self, change: impl FnOnce(&mut UiState)) {
        change(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

pub(crate) async fn register<H: Host>(host: &H) {
    let section = json!({
        "id": SECTION_ID,
        "plugin_id": ID,
        "label": "Usage",
        "icon": "activity",
        "slot": SLOT_SETTINGS,
        "order": SECTION_ORDER,
    });
    let provider = json!({
        "id": SETTINGS_PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT_SETTINGS,
        "priority": 0,
    });
    let _ = host
        .call(UI_SHELL, "register_settings_section", section)
        .await;
    let _ = host
        .call(UI_SHELL, "register_slot_provider", provider)
        .await;
}

pub(crate) fn handles(action_id: &str) -> bool {
    matches!(
        action_id,
        ACTION_SET_PRESET
            | ACTION_REFRESH
            | ACTION_TOGGLE
            | ACTION_REMOVE_ASK
            | ACTION_REMOVE_KEEP
            | ACTION_REMOVE
            | ACTION_ADD_OPEN
            | ACTION_ADD_CANCEL
            | ACTION_ADD_SUBMIT
    )
}

pub(crate) async fn render_surface<H: Host>(
    host: &H,
    ui: &SettingsUi,
) -> Result<UiSurface, HostError> {
    let mut sources: Vec<UsageSourceConfig> =
        store::list::<H, UsageSourceConfig>(host, NAMESPACE, SOURCE_KEY_PREFIX)
            .await?
            .into_iter()
            .map(|(_, cfg)| cfg)
            .collect();
    sources.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.label.cmp(&b.label)));
    let snapshots = crate::api::load_sorted_snapshots(host).await?;
    let settings = poller::load_settings(host).await?;
    let state = ui.get();
    Ok(UiSurface {
        id: SETTINGS_PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 0,
        root: view::usage_section(&sources, &snapshots, &settings, &state),
    })
}

pub(crate) async fn handle_action<H: Host>(
    host: &H,
    gate: &Gate,
    ui: &SettingsUi,
    req: UiActionReq,
) -> UiActionRes {
    actions::handle(host, gate, ui, req).await
}

pub(crate) fn field_id(generation: u64, name: &str) -> String {
    format!("dyna_model_usage.{generation}.{name}")
}

pub(crate) fn outcome(ok: bool, message: Option<String>) -> UiActionRes {
    UiActionRes {
        ok,
        message,
        data: Value::Null,
    }
}
