use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};
use nacho_contracts::services;
use nacho_kernel::{Context, KernelError, Payload};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::Notice;

pub(crate) struct ProvidersView {
    pub state: ProviderStateRes,
    pub selected: Option<String>,
    pub notice: Option<Notice>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Summary {
    pub connected: usize,
    pub total: usize,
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

pub(crate) async fn call<T: DeserializeOwned>(
    ctx: &Context,
    method: &str,
    body: &impl Serialize,
) -> Result<T, KernelError> {
    ctx.call_service(services::PROVIDERS, method, Payload::json(body)?)
        .await?
        .parse_json()
}

pub(crate) async fn get_state(ctx: Option<&Context>) -> ProviderStateRes {
    let Some(ctx) = ctx else {
        return fallback();
    };
    call(ctx, "get_state", &Value::Null)
        .await
        .unwrap_or_else(|_| fallback())
}

pub(crate) fn summary(state: &ProviderStateRes) -> Summary {
    Summary {
        connected: state.providers.iter().filter(|p| ready(p)).count(),
        total: state.providers.len(),
    }
}

pub(crate) fn ready(provider: &ProviderPreset) -> bool {
    provider.key_source != KeySource::Missing
}
