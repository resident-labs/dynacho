mod actions;
mod page;
mod view;

pub(crate) use page::entry_group;
pub(crate) use view::Summary;

use nacho_contracts::ui::UiTone;
use nacho_kernel::{Context, KernelError, Payload};

use crate::DynaModelPoolPlugin;
use crate::accounts::{self, AccountsView};

pub(crate) const ACTION_OPEN: &str = "model_pool.api_providers_open";
pub(crate) const ACTION_CLOSE: &str = "model_pool.api_providers_close";
pub(crate) const ACTION_SELECT: &str = "model_pool.api_provider_select";
pub(crate) const ACTION_SAVE: &str = "model_pool.api_provider_save";
pub(crate) const ACTION_TEST: &str = "model_pool.api_provider_test";
pub(crate) const ACTION_CLEAR: &str = "model_pool.api_provider_clear";
const ACTIONS: [&str; 6] = [
    ACTION_OPEN,
    ACTION_CLOSE,
    ACTION_SELECT,
    ACTION_SAVE,
    ACTION_TEST,
    ACTION_CLEAR,
];

pub(crate) fn handles(action_id: &str) -> bool {
    ACTIONS.contains(&action_id)
}

#[derive(Debug, Clone)]
pub(crate) struct Notice {
    pub provider_id: String,
    pub message: String,
    pub tone: UiTone,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ApiKeysView {
    pub open: bool,
    pub selected: Option<String>,
    pub notice: Option<Notice>,
}

impl DynaModelPoolPlugin {
    fn api_keys_view(&self) -> ApiKeysView {
        self.api_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_api_keys(&self, change: impl FnOnce(&mut ApiKeysView)) {
        change(&mut self.api_keys.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn context(&self) -> Option<Context> {
        self.usage
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn render_accounts(&self) -> Result<Payload, KernelError> {
        let ui = self.api_keys_view();
        let state = view::get_state(self.context().as_ref()).await;
        if ui.open {
            return Payload::json(&accounts::wrap(page::page(&view::ProvidersView {
                state,
                selected: ui.selected,
                notice: ui.notice,
            })));
        }
        let summaries = self
            .store
            .list_summaries(None)
            .map_err(crate::store_to_kernel_err)?;
        Payload::json(&accounts::surface(&AccountsView {
            accounts: summaries,
            signin: self.signin_view(),
            api: view::summary(&state),
        }))
    }
}
