use nacho_contracts::llm::{ModelConfig, ReasoningEffort};
use serde::{Deserialize, Serialize};

pub const PROFILES_SERVICE: &str = "service.dyna_profiles";

pub const METHOD_STAGE_API_TURN: &str = "stage_api_turn";

/// Concrete API target, before Rooms selects an account. Contains no credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiProfileBinding {
    pub provider_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResolveProfileRes {
    pub model_config: ModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_binding: Option<ApiProfileBinding>,
}

/// Stage once for a uniquely identified, serialized Rooms turn start, never for a resume.
#[derive(Debug, Serialize, Deserialize)]
pub struct StageApiTurnReq {
    pub session_id: String,
    pub turn_id: String,
    pub binding: ApiProfileBinding,
    pub account_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StageApiTurnRes {
    /// Pass through unchanged to the loop. The alias is valid only for this session,
    /// including parked resumes, until the next API turn is staged.
    pub model_config: ModelConfig,
}
