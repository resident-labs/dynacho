use dyna_accounts_contracts::ACCOUNTS_SERVICE as ACCOUNTS_CONTRACT_SERVICE;
use nacho_contracts::services;
use runtime_process::AGENT_CLI_RUNTIME_SERVICE;

pub const ID: &str = "dyna.acp-agent";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_acp_agent";
pub const RUNTIME_ID: &str = "agent-cli";
pub const NS: &str = "dyna_agent_cli";

pub const STORAGE_SERVICE: &str = services::STORAGE;
pub const RUNTIMES_SERVICE: &str = services::RUNTIMES;
pub const SESSION_SERVICE: &str = services::SESSION;
pub const TOOLS_SERVICE: &str = services::TOOLS;
pub const TIMER_SERVICE: &str = services::TIMER;

pub const ACCOUNTS_SERVICE: &str = ACCOUNTS_CONTRACT_SERVICE;
pub const CLI_RUNTIME_SERVICE: &str = AGENT_CLI_RUNTIME_SERVICE;

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 6] = [
    STORAGE_SERVICE,
    RUNTIMES_SERVICE,
    SESSION_SERVICE,
    TOOLS_SERVICE,
    ACCOUNTS_SERVICE,
    CLI_RUNTIME_SERVICE,
];

pub const TOPIC_UI_UPDATED: &str = "ui.updated";
pub const TOPIC_USAGE_REFRESH_REQUESTED: &str = "dyna.model_usage.refresh_requested";
pub const PRE_TURN_PRIORITY: i32 = 10;
pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:0";
