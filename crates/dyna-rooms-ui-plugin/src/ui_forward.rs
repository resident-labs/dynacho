use std::collections::BTreeMap;

use dyna_room::api::ForwardRef;
use dyna_room::types::Principal;
use nacho_contracts::ui::{Align, Axis, ButtonVariant, NodeStyle, TextSize, UiNode, UiTone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::nodes::{self, Action, FORWARD_ICON};
use crate::host::{Host, HostError, decode};
use crate::manifest::SERVICE;
use crate::rooms;
use crate::store::{self, NS_STATE};
use crate::ui;
use crate::ui_feed::OWNER_LABEL;

const QUOTES_KEY: &str = "ui_forward";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Quote {
    pub(crate) post: ForwardRef,
    pub(crate) author: String,
}

async fn quotes<H: Host + ?Sized>(host: &H) -> BTreeMap<String, Quote> {
    store::get_kv(host, NS_STATE, QUOTES_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, room_id: &str) -> Option<Quote> {
    quotes(host).await.remove(room_id)
}

async fn active_room<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    let rooms = rooms::list_rooms(host).await?.rooms;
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
    let feed = rooms::read_feed(host, &room_id, post.seq.saturating_sub(1), Some(1)).await?;
    let entry = feed
        .into_iter()
        .find(|e| e.seq == post.seq && e.id == post.event_id)
        .ok_or_else(|| HostError::new("not_found", format!("no post {}", post.event_id)))?;
    let author = match entry.from {
        Principal::Owner => OWNER_LABEL.to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Service { name } => name,
        Principal::Session { session } => rooms::list_sessions(host, &room_id)
            .await?
            .sessions
            .into_iter()
            .find(|s| s.session.id == session)
            .map_or(session, |s| s.session.name),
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
    store::put_kv(host, NS_STATE, QUOTES_KEY, all).await?;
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
