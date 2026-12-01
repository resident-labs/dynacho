use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::manifest::ROOMS_SERVICE;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomView {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Deserialize)]
struct ListRoomsRes {
    #[serde(default)]
    rooms: Vec<RoomView>,
}

#[derive(Deserialize)]
struct ListSessionsRes {
    #[serde(default)]
    sessions: Vec<SessionEntry>,
}

#[derive(Deserialize)]
struct SessionEntry {
    session: SessionStateView,
}

#[derive(Deserialize)]
struct SessionStateView {
    #[serde(default)]
    state: String,
}

pub(crate) async fn list_rooms<H: Host + ?Sized>(host: &H) -> Result<Vec<RoomView>, HostError> {
    let res: ListRoomsRes = call_json(host, ROOMS_SERVICE, "list_rooms", &Value::Null).await?;
    Ok(res.rooms)
}

pub(crate) async fn open_session_count<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<usize, HostError> {
    let res: ListSessionsRes = call_json(
        host,
        ROOMS_SERVICE,
        "list_sessions",
        &json!({ "room_id": room_id }),
    )
    .await?;
    Ok(res
        .sessions
        .iter()
        .filter(|entry| entry.session.state != "closed")
        .count())
}
