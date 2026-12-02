use serde::{Deserialize, Serialize};

use crate::manifest::{PRESET_BALANCED_SECS, PRESET_BATTERY_SAVER_SECS, PRESET_PERFORMANCE_SECS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageProviderKind {
    Codex,
    Claude,
    #[serde(alias = "opencode_go")]
    OpenCodeGo,
    #[serde(alias = "opencode_workspace")]
    OpenCodeWorkspace,
    Grok,
    Cursor,
    CliProxy,
    MistralVibe,
    Http,
}

impl UsageProviderKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::OpenCodeGo => "OpenCode Go",
            Self::OpenCodeWorkspace => "OpenCode",
            Self::Grok => "Grok",
            Self::Cursor => "Cursor",
            Self::CliProxy => "CLIProxyAPI",
            Self::MistralVibe => "Mistral Vibe",
            Self::Http => "HTTP Quota",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Codex | Self::MistralVibe => "sparkles",
            Self::Claude => "bot",
            Self::OpenCodeGo | Self::OpenCodeWorkspace => "terminal",
            Self::Grok => "zap",
            Self::Cursor => "cpu",
            Self::CliProxy => "server",
            Self::Http => "globe",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSourceMode {
    #[default]
    Poll,
    Push,
}

pub fn is_account_source(id: &str) -> bool {
    id.starts_with("account:")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSourceConfig {
    pub id: String,
    pub label: String,
    pub kind: UsageProviderKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: UsageSourceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSourceSummary {
    pub id: String,
    pub label: String,
    pub kind: UsageProviderKind,
    pub enabled: bool,
    #[serde(default)]
    pub mode: UsageSourceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub has_credentials: bool,
}

impl From<&UsageSourceConfig> for UsageSourceSummary {
    fn from(source: &UsageSourceConfig) -> Self {
        let has_credentials = source
            .token
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
            || source
                .api_key
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty());
        Self {
            id: source.id.clone(),
            label: source.label.clone(),
            kind: source.kind,
            enabled: source.enabled,
            mode: source.mode,
            endpoint: source.endpoint.clone(),
            workspace_id: source.workspace_id.clone(),
            directory: source.directory.clone(),
            plan: source.plan.clone(),
            has_credentials,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    Session,
    Weekly,
    Monthly,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    pub id: String,
    pub kind: UsageWindowKind,
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageUnavailableReason {
    Unsupported,
    ProbeFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageUnavailable {
    pub reason: UsageUnavailableReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageAccountSnapshot {
    pub id: String,
    pub label: String,
    pub provider: UsageProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub checked_at: i64,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
    #[serde(default)]
    pub zero_spend_cap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<UsageUnavailable>,
}

impl UsageAccountSnapshot {
    pub fn unavailable(
        id: String,
        label: String,
        provider: UsageProviderKind,
        checked_at: i64,
        unavailable: UsageUnavailable,
    ) -> Self {
        Self {
            id,
            label,
            provider,
            plan: None,
            email: None,
            checked_at,
            windows: Vec::new(),
            zero_spend_cap: false,
            unavailable: Some(unavailable),
        }
    }

    pub fn sort_windows(&mut self) {
        self.windows
            .sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.id.cmp(&b.id)));
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSourceSnapshot {
    pub source_id: String,
    pub label: String,
    pub kind: UsageProviderKind,
    pub checked_at: i64,
    #[serde(default)]
    pub accounts: Vec<UsageAccountSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread_providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PollingPreset {
    #[serde(alias = "fast")]
    Performance,
    #[default]
    Balanced,
    #[serde(alias = "relaxed")]
    BatterySaver,
    Manual,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSettings {
    #[serde(default)]
    pub preset: PollingPreset,
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
}

impl Default for UsageSettings {
    fn default() -> Self {
        Self {
            preset: PollingPreset::Balanced,
            poll_interval_secs: PRESET_BALANCED_SECS,
        }
    }
}

impl UsageSettings {
    pub fn effective_interval_secs(&self) -> u64 {
        match self.preset {
            PollingPreset::Performance => PRESET_PERFORMANCE_SECS,
            PollingPreset::Balanced => PRESET_BALANCED_SECS,
            PollingPreset::BatterySaver => PRESET_BATTERY_SAVER_SECS,
            PollingPreset::Manual => 0,
            PollingPreset::Custom => self.poll_interval_secs,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_poll_interval_secs() -> u64 {
    PRESET_BALANCED_SECS
}
