use nacho_contracts::ui::{Axis, NodeStyle, UiNode, UiSurface};

use crate::host::{Host, HostError};
use crate::ops::{self, RoomSummary};
use crate::ui;
use crate::ui_feed;
use crate::ui_panel;

pub(crate) const SLOT: &str = "dyna_rooms_main";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.main-view";
const SCROLL_ID_PREFIX: &str = "dyna.rooms.main-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.composer.";

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Ok(ui::surface(PROVIDER_ID, ui::empty_box()));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let ordered = ui::order_open_tree(&sessions);
    let tree =
        ui::render_session_tree(&active.id, &ordered, selection.active_session_id.as_deref());
    let rows = ui_feed::window(host, &active.id)
        .await?
        .iter()
        .map(|entry| ui_feed::row(entry, &sessions))
        .collect();
    let scroll = ui_feed::tail_scroll(format!("{SCROLL_ID_PREFIX}{}", active.id), rows);
    let composer = ui_feed::composer(
        format!("{COMPOSER_FIELD_PREFIX}{}", active.id),
        format!("Message {}", active.name),
        "rooms.post_text",
    );
    let style = NodeStyle {
        axis: Axis::Vertical,
        flex_grow: Some(1),
        ..NodeStyle::default()
    };
    let main = UiNode::Box {
        style,
        children: vec![header(active), scroll, composer],
    };
    let style = NodeStyle {
        axis: Axis::Horizontal,
        flex_grow: Some(1),
        ..NodeStyle::default()
    };
    let children = vec![main, ui_panel::panel(active, tree)];
    Ok(ui::surface(PROVIDER_ID, UiNode::Box { style, children }))
}

fn header(active: &RoomSummary) -> UiNode {
    let style = NodeStyle {
        padding_x: Some(24),
        padding_y: Some(12),
        ..NodeStyle::default()
    };
    UiNode::Box {
        style,
        children: vec![ui::header_row(active)],
    }
}
