mod actions;
mod editor;
mod nodes;
mod view;

use std::sync::Mutex;

use dyna_accounts_contracts::{AccountProvider, ModelOption, ProviderCapability};
use nacho_contracts::llm::ReasoningEffort;
use nacho_contracts::ui::{UiActionRes, UiSurface};
use serde_json::{Value, json};

pub(crate) use actions::handle_action;

use crate::host::{Host, HostError};
use crate::manifest::{ID, SERVICE};
use crate::models::Profile;
use crate::route;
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
pub(crate) const ACTION_MODEL: &str = "profiles.pick_model";
pub(crate) const ACTION_THINKING: &str = "profiles.pick_thinking";
pub(crate) const ACTION_CODEMODE_ONLY: &str = "profiles.set_codemode_only";
pub(crate) const ACTION_SAVE: &str = "profiles.save";
pub(crate) const ACTION_DELETE_ASK: &str = "profiles.delete_ask";
pub(crate) const ACTION_DELETE_KEEP: &str = "profiles.delete_keep";
pub(crate) const ACTION_DELETE: &str = "profiles.delete";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Name,
    Provider,
    Model,
    Ratings,
    Form,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EditorStatus {
    #[default]
    Editing,
    Saved,
    ConfirmingDelete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Editor {
    pub existing: Option<String>,
    pub provider: Option<String>,
    pub model: String,
    pub thinking: Option<ReasoningEffort>,
    pub codemode_only: bool,
    pub codemode_only_touched: bool,
    pub generation: u64,
    pub error: Option<(Field, String)>,
    pub status: EditorStatus,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UiState {
    pub query: String,
    pub search_generation: u64,
    pub editor: Option<Editor>,
    pub notice: Option<String>,
    pub next_generation: u64,
}

impl UiState {
    fn fresh(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn open(
        &mut self,
        profile: Option<&Profile>,
        default_provider: Option<String>,
        default_codemode_only: bool,
    ) {
        let generation = self.fresh();
        self.editor = Some(Editor {
            existing: profile.map(|p| p.name.clone()),
            provider: profile.map(|p| p.provider.clone()).or(default_provider),
            model: profile.map_or_else(String::new, |p| p.model.clone()),
            thinking: profile.and_then(|p| p.thinking),
            codemode_only: profile.map_or(default_codemode_only, |p| p.codemode_only),
            codemode_only_touched: profile.is_some(),
            generation,
            error: None,
            status: EditorStatus::Editing,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CodemodeSupport {
    Native,
    Cli,
}

pub(super) fn codemode_support(
    provider_id: Option<&str>,
    providers: &[AccountProvider],
) -> Option<CodemodeSupport> {
    let provider_id = provider_id?;
    let provider = providers
        .iter()
        .find(|provider| provider.id == provider_id)?;
    let has_runtime = provider
        .runtime_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|id| !id.is_empty());
    if !has_runtime && !provider.service.trim().is_empty() {
        Some(CodemodeSupport::Native)
    } else if has_runtime
        && provider
            .capabilities
            .contains(&ProviderCapability::CliCodemodeOnly)
    {
        Some(CodemodeSupport::Cli)
    } else {
        None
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

pub(crate) struct Data {
    pub profiles: Result<Vec<Profile>, String>,
    pub account_providers: Vec<AccountProvider>,
    pub models: Vec<ModelOption>,
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, provider: Option<&str>) -> Data {
    let profiles = store::list_profiles(host)
        .await
        .map_err(|error| error.message);
    let account_providers = route::list_account_providers(host)
        .await
        .unwrap_or_default();
    let models = match provider {
        Some(provider_id) => route::list_models(host, provider_id).await,
        None => Vec::new(),
    };
    Data {
        profiles,
        account_providers,
        models,
    }
}

pub(crate) async fn render<H: Host + ?Sized>(host: &H, ui: &Ui) -> UiSurface {
    let state = ui.get();
    let provider = state
        .editor
        .as_ref()
        .and_then(|editor| editor.provider.as_deref());
    let data = load(host, provider).await;
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 0,
        root: view::section(&state, &data),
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
