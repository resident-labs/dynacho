use nacho_contracts::ui::{UiNode, UiSurface};
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, call_json};
use crate::manifest::{ID, SERVICE, UI_SHELL};

pub(crate) const VIEW_HOME: &str = "dyna.home";
pub(crate) const SLOT_HOME_MAIN: &str = "dyna_home_main";
pub(crate) const SLOT_HOME_NOTICES: &str = "dyna.home.notices";
pub(crate) const SLOT_HOME_CARDS: &str = "dyna.home";
pub(crate) const PROVIDER_ID: &str = "dyna.home.view";
pub(crate) const PRIORITY: i32 = 10;

pub(crate) async fn mount<H: Host + ?Sized>(host: &H) {
    let view = json!({
        "id": VIEW_HOME,
        "plugin_id": ID,
        "title": "Home",
        "icon": "house",
        "slot": SLOT_HOME_MAIN,
        "order": 0,
    });
    let _ = host.call(UI_SHELL, "register_view", view).await;
    let provider = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT_HOME_MAIN,
        "priority": PRIORITY,
    });
    let _ = host
        .call(UI_SHELL, "register_slot_provider", provider)
        .await;
}

pub(crate) async fn unmount<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(UI_SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

#[derive(Deserialize)]
struct RenderSlotRes {
    nodes: Vec<UiNode>,
}

pub(crate) async fn slot_nodes<H: Host + ?Sized>(host: &H, slot: &str) -> Vec<UiNode> {
    call_json::<_, _, RenderSlotRes>(host, UI_SHELL, "render_slot", &json!({ "slot": slot }))
        .await
        .map_or_else(|_| Vec::new(), |res| res.nodes)
}

pub(crate) fn surface(root: UiNode) -> UiSurface {
    UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root,
    }
}
