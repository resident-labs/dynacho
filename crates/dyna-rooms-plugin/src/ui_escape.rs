use nacho_contracts::services;
use nacho_contracts::ui::{KeybindingScope, RegisterKeybindingsReq, UiKeybinding};
use serde_json::Value;

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_void};
use crate::manifest::{ID, SERVICE};
use crate::panel::holds;
use crate::ui_forward;

pub(crate) async fn escape<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    if holds::shown(host).await {
        return holds::close(host).await;
    }
    ui_forward::remove(host).await
}

pub(crate) async fn sync<H: Host + ?Sized>(state: &RoomsState, host: &H, wanted: bool) {
    if !state.escape_bound(wanted) {
        return;
    }
    let bindings = if wanted {
        vec![UiKeybinding {
            id: "dyna.rooms.escape".to_owned(),
            plugin_id: ID.to_owned(),
            chord: "escape".to_owned(),
            scope: KeybindingScope::Global,
            service: SERVICE.to_owned(),
            action_id: "rooms.escape".to_owned(),
            payload: Value::Null,
            priority: 1,
        }]
    } else {
        Vec::new()
    };
    let req = RegisterKeybindingsReq {
        plugin_id: ID.to_owned(),
        bindings,
    };
    let _ = call_void(host, services::UI, "register_keybindings", &req).await;
}
