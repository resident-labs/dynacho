use nacho_contracts::llm::{ModelConfig, ReasoningEffort};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::HostError;

const MAX_NAME_LEN: usize = 64;
pub(crate) const MAX_RATING: u8 = 10;
const ACCOUNT_PROVIDERS: [&str; 2] = ["anthropic", "openai"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Route {
    Accounts,
    ApiKey,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ratings {
    #[serde(default)]
    pub taste: u8,
    #[serde(default)]
    pub diagnostics: u8,
    #[serde(default)]
    pub intelligence: u8,
    #[serde(default)]
    pub cost: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Profile {
    pub name: String,
    pub provider: String,
    pub route: Route,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ReasoningEffort>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub ratings: Ratings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

impl Profile {
    pub(crate) fn validated(self) -> Result<Self, HostError> {
        let name = valid_name(&self.name)?;
        let provider = required("provider", &self.provider)?;
        let model = required("model", &self.model)?;
        if self.route == Route::Accounts && !ACCOUNT_PROVIDERS.contains(&provider.as_str()) {
            return Err(invalid(format!(
                "route accounts runs only on the Claude or ChatGPT accounts in Settings > Accounts, so its provider is anthropic or openai, not '{provider}'"
            )));
        }
        let r = self.ratings;
        if [r.taste, r.diagnostics, r.intelligence, r.cost]
            .iter()
            .any(|rating| *rating > MAX_RATING)
        {
            return Err(invalid(format!("ratings run from 0 to {MAX_RATING}")));
        }
        let description = self.description.trim().to_owned();
        Ok(Self {
            name,
            provider,
            model,
            description,
            ..self
        })
    }
}

pub(crate) fn valid_name(raw: &str) -> Result<String, HostError> {
    let name = raw.trim();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if name.is_empty() || name.len() > MAX_NAME_LEN || !name.chars().all(allowed) {
        return Err(invalid(format!(
            "a profile name is 1 to {MAX_NAME_LEN} letters, digits, '-', '_' or '.', not '{name}'"
        )));
    }
    Ok(name.to_owned())
}

fn required(field: &str, raw: &str) -> Result<String, HostError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(invalid(format!("a profile needs a {field}")));
    }
    Ok(value.to_owned())
}

fn invalid(message: String) -> HostError {
    HostError::new("invalid_profile", message)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Edit {
    Create {
        profile: Profile,
    },
    Update {
        profile: Profile,
    },
    Remove {
        name: String,
    },
    SetRoomDefault {
        #[serde(default)]
        profile: Option<String>,
    },
    SetHostDefault {
        #[serde(default)]
        profile: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct NameReq {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProfileReq {
    pub profile: Profile,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RoomDefaultReq {
    pub room_id: String,
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HostDefaultReq {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HostDefaultRes {
    pub profile: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RoomReq {
    pub room_id: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListRes {
    pub profiles: Vec<Profile>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ProfileRes {
    pub profile: Profile,
}

#[derive(Debug, Serialize)]
pub(crate) struct RemovedRes {
    pub removed: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct RoomDefaultRes {
    pub room_id: String,
    pub profile: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ResolveRes {
    pub model_config: ModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LinkEnvelope {
    pub session_id: String,
    pub room_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RoomsSession {
    pub room_id: String,
    #[serde(default)]
    pub profile: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SessionRoomRes {
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExecuteApprovedReq {
    pub kind: String,
    pub room_id: String,
    #[serde(default)]
    pub args: Value,
    pub requested_by: String,
}
