use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError};
use crate::manifest::TOPIC_ROOM_PAUSED;
use crate::rooms;
use crate::shell::{self, VIEW_ROOMS, VIEW_SESSION};
use crate::store;

const ROOMS_PANE: &str = "Settings > Rooms";

pub(crate) async fn on_event<H: Host + ?Sized>(
    host: &H,
    topic: &str,
    _data: Value,
) -> Result<(), HostError> {
    if topic != TOPIC_ROOM_PAUSED {
        return Ok(());
    }
    shell::set_home_notice(host, "").await?;
    leave_paused_room(host).await
}

async fn leave_paused_room<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let studio = store::studio_view(host).await?;
    if studio.active_view != VIEW_ROOMS && studio.active_view != VIEW_SESSION {
        return Ok(());
    }
    let selected = store::get_selection(host).await?.active_room_id;
    let mut paused = None;
    for room in rooms::list_rooms(host).await? {
        if room.paused && selected.as_deref() == Some(room.id.as_str()) {
            paused = Some(room);
        }
    }
    let Some(room) = paused else {
        return Ok(());
    };
    let notice = format!("Paused {}. It's in {ROOMS_PANE}.", room.name);
    shell::set_home_notice(host, &notice).await?;
    api::select_home(host).await?;
    Ok(())
}
