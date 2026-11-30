use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_BYTES_PER_FILE: usize = 32_768;

fn default_max_bytes_per_file() -> usize {
    DEFAULT_MAX_BYTES_PER_FILE
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSection {
    pub plugin_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptPayload {
    pub session_id: String,
    #[serde(default)]
    pub sections: Vec<SystemPromptSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsMdConfig {
    #[serde(default)]
    pub extra_paths: Vec<String>,
    #[serde(default = "default_max_bytes_per_file")]
    pub max_bytes_per_file: usize,
}

impl Default for AgentsMdConfig {
    fn default() -> Self {
        Self {
            extra_paths: Vec::new(),
            max_bytes_per_file: DEFAULT_MAX_BYTES_PER_FILE,
        }
    }
}
