use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRoomEligibilityReq {
    pub room_id: String,
    pub enrollment_id: String,
    pub eligible: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SetRoomEligibilityRes {
    pub ok: bool,
    pub room_id: String,
    pub enrollment_id: String,
    pub eligible: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListRoomEligibilityReq {
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ListRoomEligibilityRes {
    pub enrollment_ids: Vec<String>,
}
