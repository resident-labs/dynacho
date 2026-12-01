mod actions;
mod time;
#[cfg(test)]
mod time_tests;
mod view;

use std::sync::{Arc, Mutex};

use nacho_contracts::topics;
use nacho_contracts::ui::UiSurface;
use serde_json::json;

pub use actions::handle_action;

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::{ListDevicesRes, ReportedEndpoint, SessionSummary, StatusRes};
use crate::operations::LinkOperations;
use crate::sessions::SessionManager;
use crate::store;

pub const SLOT: &str = "settings:dyna-connect";
const SECTION_ID: &str = "sharing";
const SECTION_ORDER: i32 = 60;
const PROVIDER_ID: &str = "dyna.connect.sharing";
const SHELL: &str = "service.ui.shell";

pub const ACTION_START: &str = "connect.start";
pub const ACTION_CANCEL: &str = "connect.cancel";
pub const ACTION_UNLINK_ASK: &str = "connect.unlink_ask";
pub const ACTION_UNLINK: &str = "connect.unlink";
pub const ACTION_KEEP: &str = "connect.keep";
pub const ACTION_REQUIRE_APPROVAL: &str = "connect.require_approval";
pub const ACTION_APPROVE: &str = "connect.approve";
pub const ACTION_DENY: &str = "connect.deny";
pub const ACTION_REVOKE_DEVICE_ASK: &str = "connect.revoke_device_ask";
pub const ACTION_REVOKE_DEVICE: &str = "connect.revoke_device";
pub const ACTION_REVOKE_SESSION_ASK: &str = "connect.revoke_session_ask";
pub const ACTION_REVOKE_SESSION: &str = "connect.revoke_session";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    Unlink,
    Device(String),
    Session(String),
}

#[derive(Debug, Clone, Default)]
pub struct UiState {
    pub confirm: Option<Confirm>,
    pub problem: Option<String>,
    pub notice: Option<String>,
}

#[derive(Default)]
pub struct Ui(Mutex<UiState>);

impl Ui {
    pub fn get(&self) -> UiState {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, state: UiState) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

pub struct Parts {
    pub host: Arc<dyn Host>,
    pub ops: Arc<LinkOperations>,
    pub sessions: Arc<SessionManager>,
    pub relay: Option<String>,
}

pub(crate) struct Data {
    pub status: Result<StatusRes, String>,
    pub owner: Option<String>,
    pub devices: ListDevicesRes,
    pub sessions: Vec<SessionSummary>,
    pub routes: Vec<ReportedEndpoint>,
    pub now: i64,
}

async fn load(parts: &Parts) -> Data {
    let host = parts.host.as_ref();
    let status = parts
        .ops
        .status(host)
        .await
        .map_err(|error| error.to_string());
    let owner = store::get_link(host)
        .await
        .ok()
        .flatten()
        .filter(|link| link.linked && !link.owner.name.is_empty())
        .map(|link| link.owner.name);
    let devices = parts
        .sessions
        .list_devices(host)
        .await
        .unwrap_or_else(|_| ListDevicesRes {
            trusted: Vec::new(),
            pending: Vec::new(),
        });
    let sessions = parts
        .sessions
        .list_sessions(host)
        .await
        .map(|res| res.sessions)
        .unwrap_or_default();
    let routes = parts
        .sessions
        .get_routes(host, "", None)
        .await
        .map(|res| res.routes)
        .unwrap_or_default();
    Data {
        status,
        owner,
        devices,
        sessions,
        routes,
        now: host.now_secs(),
    }
}

pub async fn render(parts: &Parts, ui: &Ui) -> UiSurface {
    let data = load(parts).await;
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 0,
        root: view::section(&ui.get(), &data),
    }
}

pub async fn register(host: &dyn Host) {
    let section = json!({
        "id": SECTION_ID,
        "plugin_id": ID,
        "label": "Sharing & access",
        "icon": "shield-check",
        "slot": SLOT,
        "order": SECTION_ORDER,
    });
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT,
        "priority": 0,
    });
    let _ = host.call(SHELL, "register_settings_section", section).await;
    let _ = host.call(SHELL, "register_slot_provider", provider).await;
}

pub async fn unregister(host: &dyn Host) {
    let _ = host
        .call(SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub async fn notify(host: &dyn Host) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "connect", "plugin_id": ID }),
        )
        .await;
}

pub fn unknown_slot(slot: &str) -> HostError {
    HostError::new(
        "unknown_slot",
        format!("dyna.connect renders only {SLOT}, not {slot}"),
    )
}
