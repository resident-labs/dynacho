use std::path::Path;

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, SignInCancelReq, SignInFinishReq, SignInStartReq,
};
use serde_json::Value;

use crate::host::{HostError, HostFuture};
use crate::installer::UiNotifier;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInCompleted {
    pub account_id: String,
    pub provider_id: String,
    pub label: Option<String>,
    pub identity: String,
}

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
        system_prompt: &str,
    ) -> Result<VendorLaunchSpec, HostError>;

    fn classify_error(
        &self,
        account_dir: &Path,
        acp_session_id: &str,
        raw_error: &str,
    ) -> TurnErrorKind;

    fn list_models(&self, account_dir: Option<&Path>) -> Vec<ModelOption>;

    fn system_prompt_meta(&self, system_prompt: &str) -> Option<Value>;

    fn session_agent(&self, _session_id: &str) -> Option<String> {
        None
    }

    fn strip_tool_args(&self, args: Value) -> Value;

    fn pending_signin(&self) -> Option<PendingSignIn> {
        None
    }

    fn signin_start<'a>(
        &'a self,
        _data_dir: &'a Path,
        _req: &'a SignInStartReq,
        _notifier: Option<UiNotifier>,
    ) -> HostFuture<'a, Result<PendingSignIn, HostError>> {
        Box::pin(async {
            Err(HostError::new(
                "unsupported",
                "signin_start is not implemented for this vendor",
            ))
        })
    }

    fn signin_finish<'a>(
        &'a self,
        _data_dir: &'a Path,
        _req: &'a SignInFinishReq,
    ) -> HostFuture<'a, Result<SignInCompleted, HostError>> {
        Box::pin(async {
            Err(HostError::new(
                "unsupported",
                "signin_finish is not implemented for this vendor",
            ))
        })
    }

    fn signin_cancel<'a>(
        &'a self,
        _req: &'a SignInCancelReq,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}
