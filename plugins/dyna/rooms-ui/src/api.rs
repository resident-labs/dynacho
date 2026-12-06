use std::sync::Mutex;

use serde_json::Value;

use crate::chat::history::SessionEventsCache;
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::panel;
use crate::ui;

#[derive(Default)]
pub(crate) struct UiState {
    escape: Mutex<Option<bool>>,
    session_events: SessionEventsCache,
}

impl UiState {
    pub(crate) fn escape_bound(&self, wanted: bool) -> bool {
        let mut bound = self.escape.lock().unwrap_or_else(|err| err.into_inner());
        bound.replace(wanted) != Some(wanted)
    }

    pub(crate) fn session_events(&self) -> &SessionEventsCache {
        &self.session_events
    }

    pub(crate) fn clear(&self) {
        *self.escape.lock().unwrap_or_else(|err| err.into_inner()) = None;
        self.session_events.clear();
    }
}

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    state: &UiState,
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    match meta.method {
        "render_ui" => encode(&ui::render_ui(state, host, decode(input)?).await?),
        "ui_action" => encode(&ui::handle_action(host, decode(input)?).await),
        "register_details_provider" => panel::providers::register(host, decode(input)?).await,
        "unregister_details_provider" => panel::providers::unregister(host, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}
