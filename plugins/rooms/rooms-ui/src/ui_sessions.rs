use nacho_contracts::ui::UiSurface;

use crate::host::{Host, HostError};
use crate::rooms;
use crate::sidebar::render::sidebar;
use crate::ui;

pub(crate) const SLOT: &str = "dyna.sessions";
pub(crate) const PROVIDER_ID: &str = "dyna.rooms.sessions-panel";

pub(crate) async fn render<H: Host + ?Sized>(host: &H) -> Result<UiSurface, HostError> {
    let rooms = rooms::list_rooms(host).await?.rooms;
    let selection = ui::fetch_selection(host).await;
    let Some(active) = ui::select_active_room(&rooms, selection.active_room_id.as_deref()) else {
        return Err(HostError::new("no_room", "no room is selected"));
    };
    let sessions = rooms::list_sessions(host, &active.id).await?.sessions;
    let ordered = ui::order_open_tree(&sessions);
    let root = sidebar(active, selection.active_session_id.as_deref(), &ordered);
    Ok(ui::surface(PROVIDER_ID, root))
}
