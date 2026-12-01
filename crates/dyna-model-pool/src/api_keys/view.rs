use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, call_json};
use crate::state;

pub(crate) struct ProvidersView {
    pub state: ProviderStateRes,
    pub selected: Option<ProviderPreset>,
}

pub(crate) fn fallback() -> ProviderStateRes {
    ProviderStateRes {
        providers: Vec::new(),
        active_provider_id: String::new(),
        active_model: String::new(),
        active_reasoning_effort: None,
        active_reasoning_levels: Vec::new(),
        active_supports_vision: false,
        ready: false,
    }
}

pub(crate) async fn get_state<H: Host>(host: &H) -> ProviderStateRes {
    call_json::<_, _, ProviderStateRes>(host, services::PROVIDERS, "get_state", &Value::Null)
        .await
        .unwrap_or_else(|_| fallback())
}

pub(crate) async fn load<H: Host>(host: &H, selected_id: &str) -> ProvidersView {
    let state = get_state(host).await;
    let selected = pick(&state, selected_id);
    ProvidersView {
        state,
        selected,
    }
}

fn pick(state: &ProviderStateRes, selected_id: &str) -> Option<ProviderPreset> {
    if selected_id.is_empty() || selected_id == state::NONE_SELECTED {
        return None;
    }
    state
        .providers
        .iter()
        .find(|provider| provider.id == selected_id)
        .cloned()
}

pub(crate) fn ready(provider: &ProviderPreset) -> bool {
    provider.key_source != KeySource::Missing
}
