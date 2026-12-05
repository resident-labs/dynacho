use serde::{Deserialize, Serialize};

pub const TOPIC_ACP_TOOL_ADMISSION: &str = "dyna.tools.acp_admission";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpToolAdmission {
    pub session_id: String,
    pub loop_turn_id: u64,
    pub route_provider: String,
    pub route_model: String,
    pub account_id: Option<String>,
    pub selection: AcpToolSelection,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AcpToolSelection {
    Unresolved,
    Unmanaged,
    Admitted { direct_tool: Option<String> },
}
