use std::path::Path;

use dyna_accounts_contracts::{AccountProvider, ModelOption};
use serde_json::Value;

use crate::host::HostError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorLaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub clear_env: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnErrorKind {
    Transient {
        message: String,
    },
    UsageLimit {
        reset_at: Option<i64>,
        message: String,
    },
    Restricted {
        message: String,
    },
    BrokenSession {
        message: String,
    },
    Other {
        message: String,
    },
}

pub trait AcpVendor: Send + Sync {
    fn provider(&self) -> AccountProvider;

    fn supports_mid_turn_steer(&self) -> bool;

    fn prepare_launch(
        &self,
        account_dir: &Path,
        session_cwd: &Path,
        session_id: &str,
    ) -> Result<VendorLaunchSpec, HostError>;

    fn classify_error(
        &self,
        account_dir: &Path,
        acp_session_id: &str,
        raw_error: &str,
    ) -> TurnErrorKind;

    fn list_models(&self, account_dir: Option<&Path>) -> Vec<ModelOption>;

    fn system_prompt_meta(&self, system_prompt: &str) -> Option<Value>;

    fn strip_tool_args(&self, args: Value) -> Value;
}
