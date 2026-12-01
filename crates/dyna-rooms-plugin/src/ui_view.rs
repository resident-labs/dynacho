use dyna_room::time::Clock;
use nacho_contracts::ui::{Axis, NodeStyle, UiNode, UiSurface};

use crate::chat::{header, stage};
use crate::commands;
use crate::host::{Host, HostError};
use crate::ops;
use crate::ui;
use crate::ui_feed;
use crate::ui_forward;

pub(crate) const SLOT: &str = "dyna_rooms_main";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.main-view";
const SCROLL_ID_PREFIX: &str = "dyna.rooms.main-scroll.";
const COMPOSER_FIELD_PREFIX: &str = "dyna.rooms.composer.";

pub(crate) async fn render<H: Host + ?Sized>(
    host: &H,
    offset_minutes: i32,
) -> Result<UiSurface, HostError> {
    let rooms = ops::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Ok(ui::surface(PROVIDER_ID, ui::empty_box()));
    };
    let sessions = ops::list_sessions(host, &active.id).await?.sessions;
    let entries = ui_feed::window(host, &active.id).await?;
    let clock = Clock {
        now_ms: host.now_ms(),
        offset_minutes,
    };
    let quote = ui_forward::load(host, &active.id).await;
    let stage = stage::feed_stage(
        format!("{SCROLL_ID_PREFIX}{}", active.id),
        ui_feed::build(&entries, &sessions, clock),
        format!("{COMPOSER_FIELD_PREFIX}{}", active.id),
        &active.name,
        quote.as_ref().map(ui_forward::label),
    );
    let style = NodeStyle {
        axis: Axis::Vertical,
        flex_grow: Some(1),
        ..NodeStyle::default()
    };
    let mut children = vec![header::room_header(active)];
    children.extend(commands::banner(host, &active.id).await);
    children.push(stage);
    Ok(ui::surface(PROVIDER_ID, UiNode::Box { style, children }))
}
