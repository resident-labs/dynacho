mod actions;
mod form;
mod view;

use std::sync::Mutex;

use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::manifest::{ID, SERVICE, UI_SHELL};
use crate::native::DynaMachinesNativePlugin;

pub(crate) const SLOT_SETTINGS: &str = "settings:dyna-machines";
const SECTION_ID: &str = "machines";
const SECTION_ORDER: i32 = 25;
const SETTINGS_PROVIDER_ID: &str = "dyna.machines.settings";

pub(crate) const ACTION_PROBE: &str = "machines.probe";
pub(crate) const ACTION_SET_STATE: &str = "machines.set_state";
pub(crate) const ACTION_REMOVE_ASK: &str = "machines.remove_ask";
pub(crate) const ACTION_REMOVE_KEEP: &str = "machines.remove_keep";
pub(crate) const ACTION_REMOVE: &str = "machines.remove";
pub(crate) const ACTION_ENROLL_OPEN: &str = "machines.enroll_open";
pub(crate) const ACTION_ENROLL_CANCEL: &str = "machines.enroll_cancel";
pub(crate) const ACTION_ENROLL_SUBMIT: &str = "machines.enroll_submit";

#[derive(Debug, Clone, Default)]
pub(crate) struct UiState {
    pub enrolling: bool,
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

#[derive(Debug, Deserialize)]
struct RenderSlotReq {
    slot: String,
}

pub(crate) async fn register(ctx: &Context) {
    let section = json!({
        "id": SECTION_ID,
        "plugin_id": ID,
        "label": "Machines",
        "icon": "server",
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
    for (method, body) in [
        ("register_settings_section", section),
        ("register_slot_provider", provider),
    ] {
        if let Ok(payload) = Payload::json(&body) {
            let _ = ctx.call_service(UI_SHELL, method, payload).await;
        }
    }
}

pub(crate) async fn unregister(ctx: &Context) {
    if let Ok(payload) = Payload::json(&json!({ "plugin_id": ID })) {
        let _ = ctx.call_service(UI_SHELL, "unregister_plugin", payload).await;
    }
}

pub(crate) async fn render_surface(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    input: Payload,
) -> Result<UiSurface, KernelError> {
    let req: RenderSlotReq = input.parse_json()?;
    if req.slot != SLOT_SETTINGS {
        return Err(KernelError::plugin(
            "unknown_slot",
            "unsupported UI slot for dyna.machines",
        ));
    }
    let listed = plugin.list().await?;
    let state = ui.get();
    Ok(UiSurface {
        id: SETTINGS_PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 0,
        root: view::machines_section(&listed.machines, &state),
    })
}

pub(crate) async fn handle_action(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    req: UiActionReq,
) -> UiActionRes {
    actions::handle(plugin, ui, req).await
}

pub(crate) fn field_id(generation: u64, name: &str) -> String {
    format!("dyna_machines.{generation}.{name}")
}

pub(crate) fn outcome(ok: bool, message: Option<String>) -> UiActionRes {
    UiActionRes {
        ok,
        message,
        data: Value::Null,
    }
}
