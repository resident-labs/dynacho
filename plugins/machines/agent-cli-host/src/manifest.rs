use runtime_process::AGENT_CLI_RUNTIME_SERVICE;

pub const ID: &str = "dyna.agent-cli-host";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = AGENT_CLI_RUNTIME_SERVICE;

pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 0] = [];
