use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSurface};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, SERVICE};

pub(crate) use crate::manifest::UI_SHELL;
pub(crate) const SHELL_ID: &str = "nacho.ui.shell";
pub(crate) const SLOT_LEFT_RAIL: &str = "left_rail";
pub(crate) const SLOT_HOME_NOTICES: &str = "home_notices";
pub(crate) const SLOT_SESSIONS: &str = "dyna.sessions";
pub(crate) const VIEW_HOME: &str = "home";
pub(crate) const VIEW_PLUGINS: &str = "plugins";
pub(crate) const VIEW_ROOMS: &str = "dyna.room";
pub(crate) const VIEW_SESSION: &str = "dyna.session";
pub(crate) const VIEW_SETTINGS: &str = "dyna.settings";
pub(crate) const SLOT_PLUGINS: &str = "dyna_plugins_main";
pub(crate) const SLOT_SETTINGS: &str = "dyna_settings_main";
pub(crate) const RAIL_PROVIDER_ID: &str = "dyna.ui.rail";
pub(crate) const PLUGINS_PROVIDER_ID: &str = "dyna.ui.plugins-view";
pub(crate) const SETTINGS_PROVIDER_ID: &str = "dyna.ui.settings-view";
pub(crate) const NOTICE_PROVIDER_ID: &str = "dyna.ui.home-notice";

pub(crate) async fn mount<H: Host + ?Sized>(host: &H) {
    let settings = json!({
        "id": VIEW_SETTINGS,
        "plugin_id": ID,
        "title": "Settings",
        "icon": "settings",
        "slot": SLOT_SETTINGS,
        "order": 1,
    });
    let _ = host.call(UI_SHELL, "register_view", settings).await;
    let plugins = json!({
        "id": VIEW_PLUGINS,
        "plugin_id": ID,
        "title": "Plugins",
        "icon": "puzzle",
        "slot": SLOT_PLUGINS,
        "order": 2,
    });
    let _ = host.call(UI_SHELL, "register_view", plugins).await;
    for (id, slot) in [
        (RAIL_PROVIDER_ID, SLOT_LEFT_RAIL),
        (SETTINGS_PROVIDER_ID, SLOT_SETTINGS),
        (PLUGINS_PROVIDER_ID, SLOT_PLUGINS),
        (NOTICE_PROVIDER_ID, SLOT_HOME_NOTICES),
    ] {
        let provider = json!({
            "id": id,
            "plugin_id": ID,
            "service": SERVICE,
            "slot": slot,
            "priority": 10,
        });
        let _ = host
            .call(UI_SHELL, "register_slot_provider", provider)
            .await;
    }
    let _ = set_view(host, VIEW_HOME).await;
    if let Ok(sel) = crate::store::get_selection(host).await
        && sel.active_room_id.is_some()
    {
        crate::api::emit_selection_updated(host).await;
    }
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

pub(crate) async fn unmount<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(UI_SHELL, "unregister_plugin", json!({ "plugin_id": ID }))
        .await;
}

pub(crate) async fn action<H: Host + ?Sized>(
    host: &H,
    action_id: &str,
    payload: Value,
) -> Result<UiActionRes, HostError> {
    let req = UiActionReq {
        surface_id: ID.to_owned(),
        plugin_id: SHELL_ID.to_owned(),
        service: UI_SHELL.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    };
    decode(host.call(UI_SHELL, "ui_action", encode(&req)?).await?)
}

pub(crate) async fn set_view<H: Host + ?Sized>(host: &H, view: &str) -> Result<(), HostError> {
    action(host, "set_view", json!({ "view": view })).await?;
    Ok(())
}

pub(crate) fn surface(id: &str, root: UiNode) -> UiSurface {
    UiSurface {
        id: id.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    }
}
