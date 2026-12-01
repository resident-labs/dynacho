use nacho_contracts::ui::{ButtonVariant, UiNode};
use serde_json::Value;

use crate::chat::nodes::Action;
use crate::host::{Host, HostError};
use crate::manifest::SERVICE;
use crate::store::{self, NS_STATE};
use crate::ui;

const OPEN_KEY: &str = "ui_panel_open";

pub(crate) async fn is_open<H: Host + ?Sized>(host: &H) -> bool {
    store::get_kv::<_, bool>(host, NS_STATE, OPEN_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
}

pub(crate) async fn toggle<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    let open = is_open(host).await;
    store::put_kv(host, NS_STATE, OPEN_KEY, &!open).await?;
    if open {
        super::holds::close(host).await?;
    }
    ui::emit_ui_updated(host, "panel_toggled").await;
    Ok(Value::Null)
}

pub(crate) fn right_actions(panel_open: bool) -> UiNode {
    let (id, tooltip) = if panel_open {
        ("dyna.rooms.panel.hide", "Hide details")
    } else {
        ("dyna.rooms.panel.show", "Show details")
    };
    Action::new(id, SERVICE, "rooms.toggle_panel")
        .icon("panel-right")
        .tooltip(tooltip)
        .variant(if panel_open {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Icon
        })
        .build()
}
