use std::path::Path;
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, SignInCancelReq, SignInFinishReq, SignInStartReq,
};
use runtime_process::ProcessRuntime;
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
    AuthExpired {
        message: String,
    },
    BrokenSession {
        message: String,
    },
    Other {
        message: String,
    },
}

pub(crate) fn account_restriction_diagnostic(lower_text: &str) -> bool {
    [
        "verif",
        "restrict",
        "suspend",
        "disabled",
        "banned",
        "forbidden",
        "terms of service",
    ]
    .iter()
    .any(|stem| lower_text.contains(stem))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorTransport {
    Acp,
    ClaudeStream,
}

pub struct LaunchContext<'a> {
    pub account_dir: &'a Path,
    pub session_cwd: &'a Path,
    pub session_id: &'a str,
    pub model: &'a str,
    pub system_prompt: &'a str,
    pub mcp_servers: &'a [Value],
    pub resume_session_id: Option<&'a str>,
    pub direct_tool: Option<&'a str>,
}

pub trait AcpVendor: Send + Sync {
    fn provider(&self) -> AccountProvider;

    fn transport(&self) -> VendorTransport {
        VendorTransport::Acp
    }

    fn passes_system_prompt_at_launch(&self) -> bool {
        false
    }

    fn default_label_prefix(&self) -> &str {
        ""
    }

    fn binary_path(&self) -> Option<&Path> {
        None
    }

    fn credentials_missing(&self, _account_dir: &Path) -> bool {
        false
    }

    fn supports_mid_turn_steer(&self) -> bool;

    fn check_narrow_ready(&self) -> Result<(), HostError> {
        Ok(())
    }

    fn prepare_launch(&self, ctx: &LaunchContext<'_>) -> Result<VendorLaunchSpec, HostError>;

    fn local_mcp_launch_url(&self, _url: &str, _codemode: bool) -> Option<String> {
        None
    }

    fn classify_error(
        &self,
        account_dir: &Path,
        acp_session_id: &str,
        error: &HostError,
        now_secs: i64,
    ) -> TurnErrorKind;

    fn classify_completion(&self, _answer: &str, _now_secs: i64) -> Option<TurnErrorKind> {
        None
    }

    fn list_models(&self, account_dir: Option<&Path>) -> Vec<ModelOption>;

    fn system_prompt_meta(&self, system_prompt: &str) -> Option<Value>;

    fn session_agent(&self, _session_id: &str) -> Option<String> {
        None
    }

    fn strip_tool_args(&self, args: Value) -> Value;

    fn max_tool_result_bytes(&self) -> Option<usize> {
        None
    }

    fn supports_mcp_tool_images_for_model(&self, _model: &str) -> bool {
        false
    }

    fn pending_signin(&self) -> Option<PendingSignIn> {
        None
    }

    fn signin_start<'a>(
        &'a self,
        _data_dir: &'a Path,
        _req: &'a SignInStartReq,
        _runtime: Arc<dyn ProcessRuntime>,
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
