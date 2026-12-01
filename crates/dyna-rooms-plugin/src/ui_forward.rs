use std::collections::BTreeMap;

use dyna_room::types::Principal;
use nacho_contracts::ui::{Align, Axis, ButtonVariant, NodeStyle, TextSize, UiNode, UiTone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::nodes::{self, Action, FORWARD_ICON};
use crate::forward::{self, ForwardRef};
use crate::host::{Host, HostError, decode};
use crate::manifest::SERVICE;
use crate::ops;
use crate::store::{self, NS_META};
use crate::ui;
use crate::ui_feed::OWNER_LABEL;

const QUOTES_KEY: &str = "ui_forward";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Quote {
    pub(crate) post: ForwardRef,
    pub(crate) author: String,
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

pub(crate) async fn on_screen<H: Host + ?Sized>(host: &H) -> bool {
    match active_room(host).await {
        Ok(room_id) => load(host, &room_id).await.is_some(),
        Err(_) => false,
    }
}

pub(crate) async fn choose<H: Host + ?Sized>(host: &H, payload: Value) -> Result<Value, HostError> {
    let post: ForwardRef = decode(payload)?;
    let room_id = active_room(host).await?;
    let entry = forward::find(host, &room_id, &post).await?;
    let author = match entry.from {
        Principal::Owner => OWNER_LABEL.to_owned(),
        _ => forward::author(host, &room_id, &entry.from).await?,
    };
    let mut all = quotes(host).await;
    all.insert(room_id, Quote { post, author });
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
    ui::emit_ui_updated(host, "forward").await;
    Ok(())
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
