use nacho_contracts::llm::{ModelConfig, ReasoningEffort};
use serde::{Deserialize, Serialize};

pub const PROFILES_SERVICE: &str = "service.dyna_profiles";

pub const METHOD_STAGE_API_TURN: &str = "stage_api_turn";
pub const METHOD_VERIFY_STAGED_TURN: &str = "verify_staged_turn";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiProfileBinding {
    pub provider_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub codemode_only: bool,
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
    #[serde(default)]
    pub acp_codemode_only: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StageApiTurnReq {
    pub session_id: String,
    pub turn_id: String,
    pub binding: ApiProfileBinding,
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_tool: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StageApiTurnRes {
    pub model_config: ModelConfig,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VerifyStagedTurnReq {
    pub session_id: String,
    pub model_config: ModelConfig,
}
