pub(super) mod chat {
    use nacho_contracts::ui::{DropdownItem, DropdownSidePanel};

    use super::providers::ProvidersView;

    pub(crate) fn model_choice_items(_providers: &ProvidersView, _prefix: &str) -> Vec<DropdownItem> {
        Vec::new()
    }

    pub(crate) fn reasoning_side_panel(_providers: &ProvidersView) -> Option<DropdownSidePanel> {
        None
    }
}

pub(super) mod providers {
    use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};

    pub(crate) struct ProvidersView {
        pub state: ProviderStateRes,
        pub selected: Option<ProviderPreset>,
        pub pinned: Vec<String>,
    }

    pub(crate) fn is_pinned(pinned: &[String], provider_id: &str, model: &str) -> bool {
        pinned.iter().any(|item| item == &format!("{provider_id}:{model}"))
    }

    pub(crate) fn split_model_display(model: &str) -> (&str, Option<&str>) {
        match model.split_once('/') {
            Some((vendor, name)) if !vendor.is_empty() && !name.is_empty() => (name, Some(vendor)),
            _ => (model, None),
        }
    }

    pub(crate) fn ready(provider: &ProviderPreset) -> bool {
        provider.key_source != KeySource::Missing
    }

    pub(crate) fn model_label(state: &ProviderStateRes) -> String {
        state.active_model.clone()
    }

    pub(crate) fn active_provider_icon(state: &ProviderStateRes) -> Option<String> {
        state
            .providers
            .iter()
            .find(|provider| provider.id == state.active_provider_id)
            .and_then(|provider| provider.icon.clone())
    }
}
