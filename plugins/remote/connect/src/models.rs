use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_GRACE_SECS: u64 = 900;
pub const DEFAULT_ACCESS_SECS: u64 = 900;
pub const DEFAULT_TAILSCALE_SERVE_PORT: u16 = 443;
pub const SESSION_ABSOLUTE_SECS: i64 = 30 * 24 * 3600;
pub const TOKEN_OVERLAP_SECS: i64 = 30;
pub const GRANT_CACHE_SECS: i64 = 60;
pub const MINT_CODE_TTL_SECS: i64 = 300;
pub const APPROVAL_CODE_TTL_SECS: i64 = 600;
pub const HANDOFF_CODE_TTL_SECS: i64 = 60;
pub const NONCE_PROOF_TTL_SECS: i64 = 120;
pub const JWKS_MAX_AGE_SECS: i64 = 7 * 24 * 3600;

#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("{message}")]
    Http {
        status: u16,
        code: String,
        message: String,
    },
    #[error("storage error: {0}")]
    Storage(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("relay error: {0}")]
    Relay(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
}

impl ConnectError {
    pub fn http(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Http { status, .. } => *status,
            Self::InvalidState(_) => 409,
            Self::Crypto(_) => 403,
            Self::Storage(_) | Self::Io(_) | Self::Relay(_) => 503,
        }
    }

    pub fn error_code(&self) -> &str {
        match self {
            Self::Http { code, .. } => code.as_str(),
            Self::Storage(_) => "storage_error",
            Self::Io(_) => "io_error",
            Self::Crypto(_) => "crypto_error",
            Self::Relay(_) => "relay_error",
            Self::InvalidState(_) => "invalid_state",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectConfig {
    pub data_dir: Option<String>,
    pub bind_host: Option<String>,
    pub app_port: u16,
    pub no_tunnel: bool,
    pub relay: Option<String>,
    pub static_token: Option<String>,
    pub routes: Vec<ReportedEndpoint>,
    pub poll_interval_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Owner {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MachineInfo {
    pub id: String,
    pub name: String,
    pub owner: Owner,
    pub epoch: i64,
    pub status: String,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cards: Option<String>,
    pub relay: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRecord {
    pub relay: String,
    pub machine: String,
    pub name: String,
    pub owner: Owner,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cards: Option<String>,
    pub epoch: i64,
    pub generation: i64,
    pub linked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkAttemptState {
    #[default]
    Idle,
    Starting,
    Pending,
    Linked,
    Unlinking,
    Canceled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkAttempt {
    pub state: LinkAttemptState,
    pub id: Option<String>,
    pub user_code: Option<String>,
    pub url: Option<String>,
    pub expires: Option<i64>,
    pub poll_secret: Option<String>,
    pub relay: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectSettings {
    pub require_device_approval: bool,
    pub tailscale_serve_enabled: bool,
    pub tailscale_serve_port: u16,
    pub grace_secs: u64,
    pub access_secs: u64,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self {
            require_device_approval: false,
            tailscale_serve_enabled: false,
            tailscale_serve_port: DEFAULT_TAILSCALE_SERVE_PORT,
            grace_secs: DEFAULT_GRACE_SECS,
            access_secs: DEFAULT_ACCESS_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectSession {
    pub id: String,
    pub device: String,
    pub relay_device: String,
    pub origin: String,
    pub jkt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_jkt: Option<String>,
    pub user: String,
    pub epoch: i64,
    pub generation: i64,
    pub token_hash: String,
    pub prev_token_hash: Option<String>,
    pub prev_valid_until: Option<i64>,
    pub created: i64,
    pub grant_checked_at: i64,
    pub access_until: i64,
    pub end: i64,
}

pub(crate) fn matches_device_jkt(jkt: &str, proof_jkt: &str, trusted_jkt: Option<&str>) -> bool {
    jkt == proof_jkt || trusted_jkt == Some(jkt)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub jkt: String,
    pub verification_code: String,
    pub label: String,
    pub trusted_at: i64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub jkt: String,
    pub verification_code: String,
    pub code_hash: String,
    pub origin: String,
    pub relay_device: String,
    pub user: String,
    pub epoch: i64,
    pub generation: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonceEntry {
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedEndpoint {
    pub kind: String,
    pub http_base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRoute {
    pub kind: String,
    pub app: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StartLinkReq {
    pub relay: Option<String>,
    pub name: Option<String>,
    pub app_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartLinkRes {
    pub url: String,
    pub user_code: String,
    pub fingerprint: String,
    pub expires: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusRes {
    pub linked: bool,
    pub connector_missing: bool,
    pub attempt_state: LinkAttemptState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    pub settings: ConnectSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloRes {
    pub machine: String,
    pub origin: String,
    pub nonce: String,
    pub sig: String,
    pub relay: String,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintRes {
    pub code: String,
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeRes {
    pub ok: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExchangeReq {
    pub code: Option<String>,
    pub handoff: Option<String>,
    pub proof: String,
    pub device_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeRes {
    pub session: String,
    pub access_token: String,
    pub token_type: String,
    pub expires: i64,
    pub grant_end: i64,
    pub cookie_name: String,
    pub cookie_max_age: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPendingRes {
    pub error: String,
    pub verification_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeOutcome {
    Issued(ExchangeRes),
    ApprovalPending(ApprovalPendingRes),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RenewReq {
    pub proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewRes {
    pub access_token: String,
    pub expires: i64,
    pub grant_end: i64,
    pub grace: bool,
    pub cookie_name: String,
    pub cookie_max_age: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffReq {
    pub target: String,
    pub proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRes {
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutesRes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub current: String,
    pub routes: Vec<ReportedEndpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SetSettingsReq {
    pub require_device_approval: Option<bool>,
    pub tailscale_serve_enabled: Option<bool>,
    pub tailscale_serve_port: Option<u16>,
    pub grace_secs: Option<u64>,
    pub access_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveDeviceReq {
    pub jkt: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeDeviceReq {
    pub jkt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeSessionReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListDevicesRes {
    pub trusted: Vec<TrustedDevice>,
    pub pending: Vec<PendingApproval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub device: String,
    pub relay_device: String,
    pub origin: String,
    pub jkt: String,
    pub user: String,
    pub created: i64,
    pub access_until: i64,
    pub end: i64,
}

impl From<&ConnectSession> for SessionSummary {
    fn from(s: &ConnectSession) -> Self {
        Self {
            id: s.id.clone(),
            device: s.device.clone(),
            relay_device: s.relay_device.clone(),
            origin: s.origin.clone(),
            jkt: s.jkt.clone(),
            user: s.user.clone(),
            created: s.created,
            access_until: s.access_until,
            end: s.end,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSessionsRes {
    pub sessions: Vec<SessionSummary>,
}

#[derive(Debug, Clone, Default)]
pub struct AuthCredentials {
    pub method: String,
    pub url: String,
    pub origin: String,
    pub authorization: Option<String>,
    pub dpop: Option<String>,
    pub cookie: Option<String>,
    pub tailscale_funnel: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Session(Box<ConnectSession>),
    StaticToken,
    Expired,
    Ended,
    Unauthorized,
    Forbidden(String),
}
