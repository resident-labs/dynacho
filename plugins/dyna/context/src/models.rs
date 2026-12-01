pub use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default)]
    pub owner_utc_offset_minutes: i32,
    #[serde(default)]
    pub max_depth: usize,
}
