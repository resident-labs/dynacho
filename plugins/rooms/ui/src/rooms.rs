use serde::Deserialize;
use serde_json::Value;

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

pub(crate) async fn list_rooms<H: Host + ?Sized>(host: &H) -> Result<Vec<RoomView>, HostError> {
    let res: ListRoomsRes = call_json(host, ROOMS_SERVICE, "list_rooms", &Value::Null).await?;
    Ok(res.rooms)
}
