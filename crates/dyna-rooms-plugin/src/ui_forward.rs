use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, KeybindingScope, NodeStyle, RegisterKeybindingsReq, TextSize,
    UiKeybinding, UiNode, UiTone,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::nodes::{self, Action, FORWARD_ICON};
use crate::forward;
use crate::host::{Host, HostError, call_void, decode};
use crate::manifest::{ID, SERVICE};
use crate::ops;
use crate::store::{self, NS_META};
use crate::ui;

const QUOTES_KEY: &str = "ui_forward";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Quote {
    pub(crate) event_id: String,
    pub(crate) author: String,
}

#[derive(Deserialize)]
struct ForwardPayload {
    event_id: String,
}

async fn quotes<H: Host + ?Sized>(host: &H) -> BTreeMap<String, Quote> {
    store::get_kv(host, NS_META, QUOTES_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, room_id: &str) -> Option<Quote> {
    quotes(host).await.remove(room_id)
}

async fn active_room<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    ui::select_active_room(&rooms, selection.active_room_id.as_deref())
        .map(|room| room.id.clone())
        .ok_or_else(|| HostError::new("no_room", "no room is selected"))
}

pub(crate) async fn choose<H: Host + ?Sized>(host: &H, payload: Value) -> Result<Value, HostError> {
    let ForwardPayload { event_id } = decode(payload)?;
    let room_id = active_room(host).await?;
    let (entry, origin) = forward::find(host, &room_id, &event_id).await?;
    let author = forward::author(host, &origin, &entry.from).await?;
    let mut all = quotes(host).await;
    all.insert(room_id, Quote { event_id, author });
    save(host, &all).await?;
    Ok(Value::Null)
}

pub(crate) async fn remove<H: Host + ?Sized>(host: &H) -> Result<Value, HostError> {
    let room_id = active_room(host).await?;
    clear(host, &room_id).await?;
    Ok(Value::Null)
}

pub(crate) async fn clear<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<(), HostError> {
    let mut all = quotes(host).await;
    if all.remove(room_id).is_some() {
        save(host, &all).await?;
    }
    Ok(())
}

async fn save<H: Host + ?Sized>(host: &H, all: &BTreeMap<String, Quote>) -> Result<(), HostError> {
    store::put_kv(host, NS_META, QUOTES_KEY, all).await?;
    bind_escape(host, !all.is_empty()).await;
    ui::emit_ui_updated(host, "forward").await;
    Ok(())
}

async fn bind_escape<H: Host + ?Sized>(host: &H, quoting: bool) {
    let bindings = if quoting {
        vec![UiKeybinding {
            id: "dyna.rooms.forward.escape".to_owned(),
            plugin_id: ID.to_owned(),
            chord: "escape".to_owned(),
            scope: KeybindingScope::Global,
            service: SERVICE.to_owned(),
            action_id: "rooms.remove_forward".to_owned(),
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

pub(crate) fn label(quote: &Quote) -> UiNode {
    let icon = UiNode::Icon {
        name: FORWARD_ICON.to_owned(),
        size: Some(14),
        tone: UiTone::Muted,
        color: None,
    };
    let remove = Action::new("dyna.rooms.forward.remove", SERVICE, "rooms.remove_forward")
        .icon("x")
        .tooltip("Remove forwarded post")
        .variant(ButtonVariant::CompactIcon)
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            padding_x: Some(4),
            gap: Some(6),
            ..NodeStyle::default()
        },
        vec![
            icon,
            nodes::text("Forwarding a post from", TextSize::Xs, UiTone::Muted),
            nodes::bold(&quote.author, TextSize::Xs, UiTone::Default),
            remove,
        ],
    )
}
