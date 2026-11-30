use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::host::{Host, HostError, HostFuture};

struct Join2<A: Future, B: Future> {
    a: Option<Pin<Box<A>>>,
    b: Option<Pin<Box<B>>>,
    out_a: Option<A::Output>,
    out_b: Option<B::Output>,
}

impl<A: Future, B: Future> Unpin for Join2<A, B> {}

impl<A: Future, B: Future> Future for Join2<A, B> {
    type Output = (A::Output, B::Output);

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if let Some(fut) = self.a.as_mut()
            && let std::task::Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_a = Some(val);
            self.a = None;
        }
        if let Some(fut) = self.b.as_mut()
            && let std::task::Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_b = Some(val);
            self.b = None;
        }
        if self.out_a.is_some()
            && self.out_b.is_some()
            && let (Some(a), Some(b)) = (self.out_a.take(), self.out_b.take())
        {
            return std::task::Poll::Ready((a, b));
        }
        std::task::Poll::Pending
    }
}

pub(crate) async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    Join2 {
        a: Some(Box::pin(a)),
        b: Some(Box::pin(b)),
        out_a: None,
        out_b: None,
    }
    .await
}

pub(crate) trait CallBytes {
    fn call_bytes<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Vec<u8>,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>>;
}

impl<H: Host + ?Sized> CallBytes for H {
    fn call_bytes<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Vec<u8>,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>> {
        Box::pin(async move {
            let input: Value = serde_json::from_slice(&input)
                .map_err(|error| HostError::new("deserialize", error.to_string()))?;
            let output = self.call(service, method, input).await?;
            serde_json::to_vec(&output)
                .map_err(|error| HostError::new("serialize", error.to_string()))
        })
    }
}

pub(crate) mod state {
    use crate::host::{Host, HostError};

    pub(crate) const NONE_SELECTED: &str = "__none__";

    #[derive(Default)]
    pub(crate) struct StudioState {
        pub selected_session_id: Option<String>,
        pub sidebar_open: bool,
        pub drawer: String,
        pub selected_provider_id: String,
        pub status_banner: Option<String>,
    }

    pub(crate) async fn load<H: Host>(_host: &H) -> Result<StudioState, HostError> {
        Ok(StudioState::default())
    }

    pub(crate) fn model_pin_key(provider_id: &str, model: &str) -> String {
        format!("{provider_id}::{model}")
    }
}

pub(crate) mod runtime {
    use nacho_contracts::runtime::{ListRuntimesRes, RuntimeReadiness, RuntimeTarget};

    use crate::host::{Host, HostError};

    pub(crate) const DEFAULT_ID: &str = "local";
    pub(crate) const DEFAULT_LABEL: &str = "This machine";
    pub(crate) const DEFAULT_ICON: &str = "laptop";

    pub(crate) struct RuntimeView {
        pub list: ListRuntimesRes,
        pub active: RuntimeTarget,
    }

    pub(crate) fn default_target() -> RuntimeTarget {
        RuntimeTarget {
            id: DEFAULT_ID.to_owned(),
            plugin_id: "nacho.runtime.local".to_owned(),
            service: "service.runtime.local".to_owned(),
            label: DEFAULT_LABEL.to_owned(),
            icon: DEFAULT_ICON.to_owned(),
            description: "Run directly on this machine with direct files, shell, and Git"
                .to_owned(),
            priority: 0,
            readiness: RuntimeReadiness::Ready,
            status_detail: None,
            connect_action: None,
            connect_label: None,
            disconnect_action: None,
            deploy_plan: None,
            inventory: None,
        }
    }

    pub(crate) fn unavailable(error: &HostError) -> bool {
        error.code == "unknown"
            || error.code == "service_not_found"
            || error.message.contains("not found")
    }

    pub(crate) async fn view<H: Host>(_host: &H, _session_id: Option<&str>) -> RuntimeView {
        RuntimeView {
            list: ListRuntimesRes::default(),
            active: default_target(),
        }
    }

    pub(crate) fn icon(target: &RuntimeTarget) -> &str {
        if target.icon.is_empty() {
            DEFAULT_ICON
        } else {
            target.icon.as_str()
        }
    }
}

pub(crate) mod projects {
    use nacho_contracts::projects::{GitStatusRes, ProjectInfo};

    use crate::host::Host;

    #[derive(Default)]
    pub(crate) struct ProjectsView {
        pub projects: Vec<ProjectInfo>,
        pub active: Option<ProjectInfo>,
    }

    pub(crate) async fn load<H: Host>(_host: &H) -> ProjectsView {
        ProjectsView::default()
    }

    pub(crate) async fn status<H: Host>(_host: &H, _project_id: &str) -> GitStatusRes {
        GitStatusRes::default()
    }
}

pub(crate) mod providers {
    use nacho_contracts::llm::ReasoningEffort;
    use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};

    use super::state;
    use crate::host::Host;

    pub(crate) struct ProvidersView {
        pub state: ProviderStateRes,
        pub pinned: Vec<String>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct ModelChoice {
        pub provider_id: String,
        pub provider_label: String,
        pub provider_icon: Option<String>,
        pub model: String,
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

    pub(crate) async fn load<H: Host>(_host: &H, _selected_id: &str) -> ProvidersView {
        ProvidersView {
            state: fallback(),
            pinned: Vec::new(),
        }
    }

    pub(crate) fn is_pinned(pinned: &[String], provider_id: &str, model: &str) -> bool {
        let key = state::model_pin_key(provider_id, model);
        pinned.iter().any(|item| item == &key)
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

    pub(crate) fn reasoning_label(effort: Option<ReasoningEffort>) -> &'static str {
        match effort {
            None => "Auto",
            Some(ReasoningEffort::Off) => "Off",
            Some(ReasoningEffort::Low) => "Low",
            Some(ReasoningEffort::Medium) => "Medium",
            Some(ReasoningEffort::High) => "High",
            Some(ReasoningEffort::Extra) => "Extra",
        }
    }

    pub(crate) fn model_label(state: &ProviderStateRes) -> String {
        if state.ready && !state.active_model.is_empty() {
            let base = split_model_display(&state.active_model).0;
            match state.active_reasoning_effort {
                Some(effort) => format!("{base} · {}", reasoning_label(Some(effort))),
                None => base.to_owned(),
            }
        } else {
            "Select model".to_owned()
        }
    }

    pub(crate) fn active_provider_icon(state: &ProviderStateRes) -> Option<String> {
        if !state.ready {
            return None;
        }
        state
            .providers
            .iter()
            .find(|provider| provider.id == state.active_provider_id)
            .and_then(|provider| provider.icon.clone())
    }

    pub(crate) fn choices(state: &ProviderStateRes) -> Vec<ModelChoice> {
        let mut seen: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();
        let mut choices: Vec<ModelChoice> = Vec::new();
        for provider in state.providers.iter().filter(|provider| ready(provider)) {
            for model in &provider.models {
                if seen.insert((provider.id.as_str(), model.as_str())) {
                    choices.push(ModelChoice {
                        provider_id: provider.id.clone(),
                        provider_label: provider.label.clone(),
                        provider_icon: provider.icon.clone(),
                        model: model.clone(),
                    });
                }
            }
        }
        choices
    }
}
