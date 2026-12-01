use serde::{Deserialize, Serialize};

fn default_depth_filter() -> String {
    "all".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default = "default_depth_filter")]
    pub feed_depth_filter: String,
}

impl Default for UiSelection {
    fn default() -> Self {
        Self {
            active_room_id: None,
            active_session_id: None,
            feed_depth_filter: default_depth_filter(),
        }
    }
}
