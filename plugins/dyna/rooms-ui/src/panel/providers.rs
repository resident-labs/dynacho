use nacho_contracts::ui::UiNode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::store::{self, NS_STATE};
use crate::ui;

pub(crate) const TOPIC_READY: &str = "dyna.rooms_ui.ready";
const PREFIX: &str = "details_provider:";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DetailsProvider {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    pub method: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UnregisterReq {
    pub plugin_id: String,
}

pub(crate) async fn register<H: Host + ?Sized>(
    host: &H,
    provider: DetailsProvider,
) -> Result<Value, HostError> {
    if provider.id.trim().is_empty()
        || provider.plugin_id.trim().is_empty()
        || provider.service.trim().is_empty()
        || provider.method.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_args",
            "details provider id, plugin_id, service, and method are required",
        ));
    }
    let key = format!("{PREFIX}{}", provider.id);
    store::put_kv(host, NS_STATE, &key, &provider).await?;
    ui::emit_ui_updated(host, "details_providers").await;
    Ok(Value::Null)
}

pub(crate) async fn unregister<H: Host + ?Sized>(
    host: &H,
    req: UnregisterReq,
) -> Result<Value, HostError> {
    let entries = store::list_kv::<_, DetailsProvider>(host, NS_STATE, PREFIX).await?;
    for (key, provider) in entries {
        if provider.plugin_id == req.plugin_id {
            let _ = store::del_kv(host, NS_STATE, &key).await;
        }
    }
    ui::emit_ui_updated(host, "details_providers").await;
    Ok(Value::Null)
}

pub(crate) async fn render_all<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Vec<UiNode> {
    let Ok(entries) = store::list_kv::<_, DetailsProvider>(host, NS_STATE, PREFIX).await else {
        return Vec::new();
    };
    let mut providers: Vec<DetailsProvider> = entries.into_iter().map(|(_, p)| p).collect();
    providers.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    let req = json!({ "room_id": room_id, "session_id": session_id });
    let mut nodes = Vec::new();
    for provider in providers {
        if let Ok(node) = call_json::<_, _, UiNode>(host, &provider.service, &provider.method, &req).await {
            nodes.push(node);
        }
    }
    nodes
}
