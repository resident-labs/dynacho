mod actions;
mod editor;
mod nodes;
mod view;

use std::sync::Mutex;

use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::providers::{ProviderPreset, ProviderStateRes};
use nacho_contracts::services;
use nacho_contracts::ui::{UiActionRes, UiSurface};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) use actions::handle_action;

use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, ROOMS_SERVICE, SERVICE};
use crate::models::{Profile, Route};
use crate::store;

pub(crate) const SLOT: &str = "settings:dyna-profiles";
const SECTION_ID: &str = "profiles";
const SECTION_ORDER: i32 = 10;
const PROVIDER_ID: &str = "dyna.profiles.settings";
const SHELL: &str = "service.ui.shell";

pub(crate) const ACTION_SEARCH: &str = "profiles.search";
pub(crate) const ACTION_NEW: &str = "profiles.new";
pub(crate) const ACTION_OPEN: &str = "profiles.open";
pub(crate) const ACTION_CLOSE: &str = "profiles.close";
pub(crate) const ACTION_PROVIDER: &str = "profiles.pick_provider";
pub(crate) const ACTION_THINKING: &str = "profiles.pick_thinking";
pub(crate) const ACTION_SAVE: &str = "profiles.save";
pub(crate) const ACTION_DELETE_ASK: &str = "profiles.delete_ask";
pub(crate) const ACTION_DELETE_KEEP: &str = "profiles.delete_keep";
pub(crate) const ACTION_DELETE: &str = "profiles.delete";
pub(crate) const ACTION_ROOM_DEFAULT: &str = "profiles.room_default";
pub(crate) const ACTION_HOST_DEFAULT: &str = "profiles.host_default";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Choice {
    pub route: Route,
    pub provider: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Name,
    Provider,
    Model,
    Ratings,
    Cap,
    Form,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Editor {
    pub existing: Option<String>,
    pub choice: Option<Choice>,
    pub thinking: Option<ReasoningEffort>,
    pub generation: u64,
    pub error: Option<(Field, String)>,
    pub saved: bool,
    pub confirming: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UiState {
    pub query: String,
    pub search_generation: u64,
    pub editor: Option<Editor>,
    pub notice: Option<String>,
    pub room_error: Option<String>,
    pub next_generation: u64,
}

impl UiState {
    fn fresh(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn open(&mut self, profile: Option<&Profile>) {
        let generation = self.fresh();
        self.editor = Some(Editor {
            existing: profile.map(|p| p.name.clone()),
            choice: Some(profile.map_or_else(
                || Choice {
                    route: Route::Accounts,
                    provider: "anthropic".to_owned(),
                },
                |p| Choice {
                    route: p.route,
                    provider: p.provider.clone(),
                },
            )),
            thinking: profile.and_then(|p| p.thinking),
            generation,
            error: None,
            saved: false,
            confirming: false,
        });
    }
}

#[derive(Default)]
pub(crate) struct Ui(Mutex<UiState>);

impl Ui {
    pub(crate) fn get(&self) -> UiState {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, state: UiState) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

pub(crate) fn field_id(kind: &str, generation: u64) -> String {
    format!("profile_{kind}_{generation}")
}

pub(crate) struct RoomRow {
    pub id: String,
    pub name: String,
    pub paused: bool,
    pub default: Option<String>,
}

pub(crate) struct Data {
    pub profiles: Result<Vec<Profile>, String>,
    pub presets: Vec<ProviderPreset>,
    pub rooms: Vec<RoomRow>,
    pub host_default: Option<String>,
}

impl Data {
    pub(crate) fn defaults_of(&self, name: &str) -> Vec<String> {
        let mut places: Vec<String> = self
            .rooms
            .iter()
            .filter(|room| room.default.as_deref() == Some(name))
            .map(|room| room.name.clone())
            .collect();
        if self.host_default.as_deref() == Some(name) {
            places.insert(0, "the host".to_owned());
        }
        places
    }
}

#[derive(Deserialize)]
struct RoomItem {
    id: String,
    name: String,
    #[serde(default)]
    paused: bool,
}

#[derive(Deserialize)]
struct RoomList {
    rooms: Vec<RoomItem>,
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H) -> Data {
    let profiles = store::list_profiles(host)
        .await
        .map_err(|error| error.message);
    let presets =
        call_json::<_, _, ProviderStateRes>(host, services::PROVIDERS, "get_state", &Value::Null)
            .await
            .map(|state| state.providers)
            .unwrap_or_default();
    let listed = call_json::<_, _, RoomList>(host, ROOMS_SERVICE, "list_rooms", &json!({}))
        .await
        .map(|list| list.rooms)
        .unwrap_or_default();
    let own = store::own_room_defaults(host).await.unwrap_or_default();
    let rooms = listed
        .into_iter()
        .map(|room| RoomRow {
            default: own
                .iter()
                .find(|(room_id, _)| *room_id == room.id)
                .map(|(_, name)| name.clone()),
            id: room.id,
            name: room.name,
            paused: room.paused,
        })
        .collect();
    Data {
        profiles,
        presets,
        rooms,
        host_default: store::get_host_default(host).await.ok().flatten(),
    }
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H, ui: &Ui) -> UiSurface {
    let data = load(host).await;
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 0,
        root: view::section(&ui.get(), &data),
    }
}

pub(crate) async fn register<H: Host + ?Sized>(host: &H) {
    let section = json!({
        "id": SECTION_ID,
        "plugin_id": ID,
        "label": "Profiles",
        "icon": "sliders-horizontal",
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

pub(crate) async fn unregister<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub(crate) fn unknown_slot(slot: &str) -> HostError {
    HostError::new(
        "unknown_slot",
        format!("dyna.profiles renders only {SLOT}, not {slot}"),
    )
}

pub(crate) fn outcome(result: Result<(), String>) -> UiActionRes {
    let ok = result.is_ok();
    UiActionRes {
        ok,
        message: result.err(),
        data: Value::Null,
    }
}
