mod account_id;
#[cfg(test)]
mod tests;

pub use account_id::{ReservedAccountId, validate_account_write_id};

use serde::{Deserialize, Serialize};

pub const ACCOUNTS_SERVICE: &str = "service.dyna_accounts";
pub const AUTH_RETRY_COOLDOWN_CODE: &str = "account_auth_retry_cooldown";
pub const AUTH_RETRY_COOLDOWN_MS: u64 = 15_000;
pub const MODEL_CAPACITY_COOLDOWN_CODE: &str = "model_capacity_cooldown";
pub const MODEL_CAPACITY_DEFAULT_COOLDOWN_SECS: u64 = 15;
pub const MODEL_CAPACITY_MAX_COOLDOWN_SECS: u64 = 60;
pub const TOPIC_ACCOUNT_SWITCH: &str = "dyna.accounts.switch";

pub const REGISTER_PROVIDER: &str = "register_provider";
pub const UNREGISTER_PLUGIN: &str = "unregister_plugin";
pub const ACQUIRE_ACCOUNT: &str = "acquire_account";
pub const REPORT_OUTCOME: &str = "report_outcome";
pub const PUBLISH_READING: &str = "publish_reading";
pub const RESET_ACCOUNT_CONVERSATION: &str = "reset_account_conversation";
pub const CHECK_NARROW_READY: &str = "check_narrow_ready";
pub const SESSION_BINDING: &str = "session_binding";
pub const CLEAR_SESSION_AFFINITY: &str = "clear_session_affinity";
pub const SET_SOFT_PIN: &str = "set_soft_pin";
pub const CLEAR_SOFT_PIN: &str = "clear_soft_pin";
pub const START_AVAILABILITY: &str = "start_availability";
pub const ROUTING_SNAPSHOT: &str = "routing_snapshot";
pub const SET_ACCOUNT_STATE: &str = "set_account_state";
pub const UPSERT_ACCOUNT: &str = "upsert_account";
pub const LIST_ACCOUNTS: &str = "list_accounts";
pub const IMPORT_ACCOUNTS: &str = "import_accounts";

pub const SIGNIN_PENDING: &str = "signin_pending";
pub const ACCOUNT_DELETE_CREDENTIALS: &str = "account_delete_credentials";
pub const REFRESH_USAGE: &str = "refresh_usage";

pub const LIST_ACCOUNT_PROVIDERS: &str = "list_account_providers";

pub const SIGNIN_START: &str = "signin_start";
pub const SIGNIN_FINISH: &str = "signin_finish";
pub const SIGNIN_CANCEL: &str = "signin_cancel";
pub const ACCOUNT_REMOVE: &str = "account_remove";
pub const ACCOUNT_SET_PREFERRED: &str = "account_set_preferred";
pub const ACCOUNT_SET_SERVES: &str = "account_set_serves";
pub const ACCOUNT_CLEAR_LIMIT: &str = "account_clear_limit";
pub const LIST_MODELS: &str = "list_models";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Active,
    SignInExpired,
    Quarantined,
    Staged,
}

pub fn is_active_for_provider(
    account_provider: &str,
    state: AccountState,
    requested_provider: &str,
) -> bool {
    account_provider == requested_provider && state == AccountState::Active
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCapability {
    Usage,
    Preferred,
    Serves,
    QuotaHandoff,
    CliCodemodeOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountAction {
    Remove,
    Reconnect,
    ClearLimit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowStatus {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    SignIn,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProvider {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default)]
    pub auth_kind: AuthKind,
    #[serde(default)]
    pub capabilities: Vec<ProviderCapability>,
}

impl AccountProvider {
    pub fn supports_quota_handoff(&self) -> bool {
        self.capabilities
            .contains(&ProviderCapability::QuotaHandoff)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountItem {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serves: Option<Vec<String>>,
    #[serde(default)]
    pub actions: Vec<AccountAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Vec<WindowStatus>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignInStep {
    #[serde(rename = "oauth_link")]
    OAuthLink {
        auth_url: String,
        instructions: String,
        placeholder: String,
    },
    ApiKey {
        instructions: String,
        placeholder: String,
        label_placeholder: String,
    },
    BrowserPoll {
        auth_url: String,
        instructions: String,
    },
    Installing {
        title: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSignIn {
    pub attempt_id: String,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_account_id: Option<String>,
    pub step: SignInStep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListAccountProvidersRes {
    #[serde(default)]
    pub providers: Vec<AccountProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInStartReq {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_account_id: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInFinishReq {
    pub attempt_id: String,
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInFinishRes {
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInCancelReq {
    pub attempt_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdReq {
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteAccountCredentialsReq {
    pub provider_id: String,
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSetPreferredReq {
    pub account_id: String,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSetServesReq {
    pub account_id: String,
    #[serde(default)]
    pub serves: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListModelsReq {
    pub provider_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListModelsRes {
    #[serde(default)]
    pub models: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSwitchEvent {
    pub session_id: String,
    pub provider_id: String,
    pub from_account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_turn_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetAccountConversationReq {
    pub session_id: String,
    pub provider_id: String,
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckNarrowReadyReq {
    pub provider_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBindingReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBindingRes {
    pub owner: Option<NativeSessionOwner>,
    pub abandoned_native: Option<NativeSessionOwner>,
    pub unusable: bool,
    pub in_flight: bool,
    pub last_prompt: Option<PromptDelivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSessionOwner {
    pub provider_id: String,
    pub account_id: String,
    pub native_session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDelivery {
    pub turn_id: u64,
    pub outcome: PromptOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_reason: Option<PromptRefusalReason>,
}

impl PromptDelivery {
    pub fn new(turn_id: u64, outcome: PromptOutcome) -> Self {
        Self {
            turn_id,
            outcome,
            refusal_reason: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptRefusalReason {
    NativeSessionLost,
    ModelSwitchUnsupported,
    SameNativeIdReturned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOutcome {
    RefusedBeforePrompt,
    PromptDropped,
    Accepted,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterProviderReq {
    pub plugin_id: String,
    pub provider: AccountProvider,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterPluginReq {
    pub plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub window_secs: i64,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceState {
    Subscription,
    Prepaid,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaReading {
    pub observed_at: i64,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    pub balance: BalanceState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireAccountReq {
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_account_id: Option<String>,
    #[serde(default)]
    pub continuing: bool,
    #[serde(default)]
    pub tried: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcquireAccountRes {
    Use {
        account_id: String,
    },
    Switch {
        from_account_id: String,
    },
    Cooldown {
        retry_after_ms: u64,
    },
    Unavailable {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAvailabilityRequest {
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_account_id: Option<String>,
    #[serde(default)]
    pub continuing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartAvailability {
    Usable,
    Wait {
        #[serde(default)]
        provider_name: String,
        retry_at_ms: Option<i64>,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccountOutcome {
    Success,
    QuotaRefusal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
        #[serde(default)]
        model_scoped: bool,
    },
    Cooldown {
        duration_ms: u64,
        #[serde(default)]
        model_scoped: bool,
    },
    Quarantine {
        #[serde(default)]
        permanent: bool,
        reason: String,
        #[serde(default = "default_true")]
        allow_switch: bool,
    },
    Unauthorized,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportOutcomeReq {
    pub provider_id: String,
    pub account_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_turn_id: Option<u64>,
    #[serde(default)]
    pub continuing: bool,
    pub outcome: AccountOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReportOutcomeRes {
    Ok,
    Switch { from_account_id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishReadingReq {
    pub account_id: String,
    pub reading: QuotaReading,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearSessionAffinityReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSoftPinReq {
    pub session_id: String,
    pub provider_id: String,
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearSoftPinReq {
    pub session_id: String,
    pub provider_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingSnapshotReq {
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingAccountView {
    pub account_id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoutingSnapshotRes {
    #[serde(default)]
    pub accounts: Vec<RoutingAccountView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAccountStateReq {
    pub account_id: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertAccountReq {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListAccountsReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListAccountsRes {
    #[serde(default)]
    pub accounts: Vec<AccountSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportAccountEntry {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub identity: String,
    pub state: AccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreferenceEntry {
    pub provider_id: String,
    pub account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImportAccountsReq {
    #[serde(default)]
    pub accounts: Vec<ImportAccountEntry>,
    #[serde(default)]
    pub preferences: Vec<ImportPreferenceEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SignInPendingRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingSignIn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RefreshUsageReq {
    #[serde(default)]
    pub account_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountReadingEntry {
    pub account_id: String,
    pub reading: QuotaReading,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUsageError {
    pub account_id: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RefreshUsageRes {
    #[serde(default)]
    pub readings: Vec<AccountReadingEntry>,
    #[serde(default)]
    pub errors: Vec<AccountUsageError>,
}
