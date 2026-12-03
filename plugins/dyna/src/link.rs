use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}
