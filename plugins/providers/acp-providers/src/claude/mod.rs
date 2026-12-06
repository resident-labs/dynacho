pub mod config;
pub mod errors;
pub mod login;
pub mod stream;
pub mod usage;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, ProviderCapability, SignInCancelReq,
    SignInFinishReq, SignInStartReq,
};
use runtime_process::ProcessRuntime;
use serde_json::Value;

use crate::claude::config::SessionArg;
use crate::claude::login::ClaudeLoginManager;
use crate::host::{HostError, HostFuture};
use crate::installer::{
    CLAUDE_CHECK_ARGS, InstallManager, InstallRequest, InstallSpec, UiNotifier,
    claude_install_spec, is_binary_supported,
};
use crate::manifest::{RUNTIME_ID, SERVICE};
use crate::vendor::{
    AcpVendor, LaunchContext, SignInCompleted, TurnErrorKind, VendorLaunchSpec, VendorTransport,
};

pub const PROVIDER_ID: &str = "claude-code";
const CLAUDE_ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><path d="M14.2 4h2.5L22 20h-2.6L14.2 4ZM7.1 4h2.7L15 20h-2.6l-1.1-3.5H5.7L4.6 20H2L7.1 4Zm-.7 10.3h4.1L8.4 7.7l-2 6.6Z"/></svg>"#;

pub struct ClaudeVendor {
    binary_path: PathBuf,
    login: Arc<ClaudeLoginManager>,
    installer: InstallManager,
    install_override: Option<InstallSpec>,
    managed_mcp_check: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ClaudeVendor {
    pub fn new(binary_path: PathBuf) -> Self {
        Self {
            binary_path,
            login: Arc::new(ClaudeLoginManager::default()),
            installer: InstallManager::default(),
            install_override: None,
            managed_mcp_check: Arc::new(config::has_managed_mcp_config),
        }
    }

    pub fn with_install_spec(mut self, spec: InstallSpec) -> Self {
        self.install_override = Some(spec);
        self
    }

    pub fn with_managed_mcp_check(
        mut self,
        check: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.managed_mcp_check = check;
        self
    }
}

impl AcpVendor for ClaudeVendor {
    fn provider(&self) -> AccountProvider {
        AccountProvider {
            id: PROVIDER_ID.to_owned(),
            name: "Claude Code".to_owned(),
            icon: CLAUDE_ICON.to_owned(),
            service: SERVICE.to_owned(),
            runtime_id: Some(RUNTIME_ID.to_owned()),
            auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
            capabilities: vec![
                ProviderCapability::Preferred,
                ProviderCapability::CliCodemodeOnly,
            ],
        }
    }

    fn transport(&self) -> VendorTransport {
        VendorTransport::ClaudeStream
    }

    fn passes_system_prompt_at_launch(&self) -> bool {
        true
    }

    fn default_label_prefix(&self) -> &str {
        "Claude Code"
    }

    fn binary_path(&self) -> Option<&Path> {
        Some(self.binary_path.as_path())
    }

    fn credentials_missing(&self, account_dir: &Path) -> bool {
        !account_dir.join(config::CREDENTIALS_FILE).is_file()
    }

    fn supports_mid_turn_steer(&self) -> bool {
        true
    }

    fn check_narrow_ready(&self) -> Result<(), HostError> {
        if (self.managed_mcp_check)() {
            return Err(HostError::new(
                "claude_managed_mcp_conflict",
                "Host managed-mcp.json conflicts with codemode-only Claude Code mode.",
            ));
        }
        Ok(())
    }

    fn prepare_launch(&self, ctx: &LaunchContext<'_>) -> Result<VendorLaunchSpec, HostError> {
        let narrow = ctx.direct_tool.is_some();
        if narrow {
            self.check_narrow_ready()?;
        }
        config::write_account_settings(ctx.account_dir)?;
        let session_dir = ctx.session_cwd.parent().unwrap_or(ctx.session_cwd);
        let tmp_dir = session_dir.join("tmp");
        config::ensure_private_dir(&tmp_dir)?;
        let mcp_path = config::write_session_mcp_config(session_dir, ctx.mcp_servers)?;
        let prompt_path = config::write_session_system_prompt(session_dir, ctx.system_prompt)?;
        let fresh_id;
        let session_arg = match ctx.resume_session_id {
            Some(existing) if !existing.trim().is_empty() => SessionArg::Resume(existing),
            _ => {
                fresh_id = config::generate_uuid_v4()?;
                SessionArg::New(&fresh_id)
            }
        };
        let use_strict_mcp = narrow || !(self.managed_mcp_check)();
        let args = config::stream_args(
            &mcp_path,
            &prompt_path,
            ctx.model,
            session_arg,
            use_strict_mcp,
        );
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let mut env = config::build_clean_env(&base_env, ctx.account_dir, &tmp_dir, false);
        if narrow {
            config::apply_narrow_env(&mut env);
        }
        Ok(VendorLaunchSpec {
            program: self.binary_path.to_string_lossy().into_owned(),
            args,
            env,
            clear_env: true,
        })
    }

    fn classify_error(
        &self,
        _account_dir: &Path,
        _acp_session_id: &str,
        error: &HostError,
        now_secs: i64,
    ) -> TurnErrorKind {
        if error.code == "claude_result_error"
            && error.message == "Failed to authenticate: OAuth session expired and could not be refreshed"
        {
            return TurnErrorKind::AuthExpired {
                message: error.message.clone(),
            };
        }
        errors::classify_text(&error.to_string(), now_secs)
    }

    fn list_models(&self, _account_dir: Option<&Path>) -> Vec<ModelOption> {
        default_models()
    }

    fn system_prompt_meta(&self, _system_prompt: &str) -> Option<Value> {
        None
    }

    fn strip_tool_args(&self, args: Value) -> Value {
        args
    }

    fn supports_mcp_tool_images_for_model(&self, model: &str) -> bool {
        let m = model.trim().to_ascii_lowercase();
        m.starts_with("claude-") || matches!(m.as_str(), "opus" | "sonnet" | "haiku")
    }

    fn pending_signin(&self) -> Option<PendingSignIn> {
        self.installer.pending().or_else(|| self.login.pending())
    }

    fn signin_start<'a>(
        &'a self,
        data_dir: &'a Path,
        req: &'a SignInStartReq,
        runtime: Arc<dyn ProcessRuntime>,
        notifier: Option<UiNotifier>,
    ) -> HostFuture<'a, Result<PendingSignIn, HostError>> {
        Box::pin(async move {
            if is_binary_supported(&*runtime, &self.binary_path, CLAUDE_CHECK_ARGS, data_dir).await
            {
                self.installer.cancel_all().await;
                return self
                    .login
                    .start_login(
                        &*runtime,
                        &self.binary_path,
                        data_dir,
                        req.reconnect_account_id.clone(),
                    )
                    .await;
            }
            let spec = self
                .install_override
                .clone()
                .unwrap_or_else(|| claude_install_spec(data_dir, &self.binary_path));
            let login = Arc::clone(&self.login);
            let binary_path = self.binary_path.clone();
            let data_dir_owned = data_dir.to_path_buf();
            let reconnect = req.reconnect_account_id.clone();
            let install_runtime = Arc::clone(&runtime);
            self.installer
                .start(InstallRequest {
                    provider_id: PROVIDER_ID.to_owned(),
                    cli_name: "Claude Code CLI".to_owned(),
                    binary_path: self.binary_path.clone(),
                    check_args: CLAUDE_CHECK_ARGS,
                    data_dir: data_dir.to_path_buf(),
                    reconnect_account_id: req.reconnect_account_id.clone(),
                    spec,
                    runtime: install_runtime,
                    notifier,
                    on_installed: Box::new(move || {
                        let runtime = Arc::clone(&runtime);
                        Box::pin(async move {
                            login
                                .start_login(&*runtime, &binary_path, &data_dir_owned, reconnect)
                                .await
                                .map(|_| ())
                        })
                    }),
                })
                .await
        })
    }

    fn signin_finish<'a>(
        &'a self,
        data_dir: &'a Path,
        req: &'a SignInFinishReq,
    ) -> HostFuture<'a, Result<SignInCompleted, HostError>> {
        Box::pin(async move {
            let (account_id, label, identity) = self.login.finish_login(req, data_dir).await?;
            Ok(SignInCompleted {
                account_id,
                provider_id: PROVIDER_ID.to_owned(),
                label,
                identity,
            })
        })
    }

    fn signin_cancel<'a>(
        &'a self,
        req: &'a SignInCancelReq,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            self.installer.cancel(&req.attempt_id).await;
            self.login.cancel_login(&req.attempt_id).await
        })
    }
}

fn default_models() -> Vec<ModelOption> {
    [
        ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
        ("claude-opus-4-6", "Claude Opus 4.6"),
        ("claude-haiku-4-5", "Claude Haiku 4.5"),
    ]
    .into_iter()
    .map(|(id, label)| ModelOption {
        id: id.to_owned(),
        label: Some(label.to_owned()),
    })
    .collect()
}
