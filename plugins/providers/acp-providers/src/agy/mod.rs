pub mod binary;
pub mod config;
pub mod errors;
pub mod hook;
pub mod login;
pub mod session_db;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, ProviderCapability, SignInCancelReq,
    SignInFinishReq, SignInStartReq,
};
use runtime_process::ProcessRuntime;
use serde_json::{Value, json};

use crate::agy::login::LoginManager;
use crate::host::{HostError, HostFuture};
use crate::installer::{
    AGY_CHECK_ARGS, InstallManager, InstallRequest, InstallSpec, UiNotifier, agy_install_spec,
    is_binary_supported,
};
use crate::manifest::{RUNTIME_ID, SERVICE};
use crate::vendor::{AcpVendor, LaunchContext, SignInCompleted, TurnErrorKind, VendorLaunchSpec};

pub const PROVIDER_ID: &str = "antigravity";
pub const DISABLED_TOOLS_NOTE: &str = "Antigravity's built-in local tools (`run_command`, `read_file`, `write_file`, `edit_file`, `search_web`, `schedule`, `invoke_subagent`, `define_subagent`, `manage_subagents`, `send_message`, `swarm`, `run_workflow`, `ask_question`, etc.) are disabled by pre-tool hook and will be denied. Ignore them and use only the `sandbox_*` and configured MCP tools.";
const GEMINI_ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><path d="M12 2c.7 5.2 4.8 9.3 10 10-5.2.7-9.3 4.8-10 10-.7-5.2-4.8-9.3-10-10 5.2-.7 9.3-4.8 10-10Z"/></svg>"#;

pub struct AgyVendor {
    binary_path: PathBuf,
    hook_binary: String,
    login: Arc<LoginManager>,
    installer: InstallManager,
    install_override: Option<InstallSpec>,
}

impl AgyVendor {
    pub fn new(binary_path: PathBuf, hook_binary: impl Into<String>) -> Self {
        Self {
            binary_path,
            hook_binary: hook_binary.into(),
            login: Arc::new(LoginManager::default()),
            installer: InstallManager::default(),
            install_override: None,
        }
    }

    pub fn with_install_spec(mut self, spec: InstallSpec) -> Self {
        self.install_override = Some(spec);
        self
    }
}

impl AcpVendor for AgyVendor {
    fn provider(&self) -> AccountProvider {
        AccountProvider {
            id: PROVIDER_ID.to_owned(),
            name: "Antigravity".to_owned(),
            icon: GEMINI_ICON.to_owned(),
            service: SERVICE.to_owned(),
            runtime_id: Some(RUNTIME_ID.to_owned()),
            auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
            capabilities: vec![
                ProviderCapability::Preferred,
                ProviderCapability::QuotaHandoff,
                ProviderCapability::CliCodemodeOnly,
            ],
        }
    }

    fn default_label_prefix(&self) -> &str {
        "Antigravity"
    }

    fn credentials_missing(&self, account_dir: &Path) -> bool {
        !account_dir
            .join(config::APP_DATA_DIR)
            .join(login::TOKEN_FILE)
            .is_file()
    }

    fn supports_mid_turn_steer(&self) -> bool {
        false
    }

    fn prepare_launch(&self, ctx: &LaunchContext<'_>) -> Result<VendorLaunchSpec, HostError> {
        let allowed_servers = crate::mcp::allowed_mcp_server_names(ctx.mcp_servers);
        config::write_account_config(ctx.account_dir, &self.hook_binary, &allowed_servers)?;
        let tmp_dir = ctx
            .session_cwd
            .parent()
            .unwrap_or(ctx.session_cwd)
            .join("tmp");
        std::fs::create_dir_all(&tmp_dir)
            .map_err(|err| HostError::new("agy_launch", err.to_string()))?;
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let mut env = config::build_clean_env(&base_env, ctx.account_dir, &tmp_dir, false);
        env.push((
            hook::ALLOWED_MCP_SERVERS_ENV.to_owned(),
            allowed_servers.join(","),
        ));
        Ok(VendorLaunchSpec {
            program: self.binary_path.to_string_lossy().into_owned(),
            args: config::acp_args(ctx.account_dir, &[]),
            env,
            clear_env: true,
        })
    }

    fn classify_error(
        &self,
        account_dir: &Path,
        acp_session_id: &str,
        error: &HostError,
        now_secs: i64,
    ) -> TurnErrorKind {
        let current = errors::classify_error(error, now_secs);
        if matches!(
            current,
            TurnErrorKind::Restricted { .. } | TurnErrorKind::UsageLimit { .. }
        ) {
            return current;
        }
        if let Some(saved) = session_db::read_last_error_step(account_dir, acp_session_id)
            && errors::is_restricted(&saved)
        {
            return TurnErrorKind::Restricted {
                message: errors::safe_message(&saved),
            };
        }
        current
    }

    fn classify_completion(&self, answer: &str) -> Option<String> {
        errors::classify_completion(answer)
    }

    fn list_models(&self, account_dir: Option<&Path>) -> Vec<ModelOption> {
        if let Some(dir) = account_dir
            && let Some(models) = read_cached_models(dir)
            && !models.is_empty()
        {
            return models;
        }
        default_models()
    }

    fn system_prompt_meta(&self, system_prompt: &str) -> Option<Value> {
        let trimmed = system_prompt.trim();
        let append = if trimmed.is_empty() {
            DISABLED_TOOLS_NOTE.to_owned()
        } else {
            format!("{trimmed}\n\n{DISABLED_TOOLS_NOTE}")
        };
        Some(json!({
            "antigravity": {
                "systemPrompt": {
                    "append": append,
                }
            }
        }))
    }

    fn strip_tool_args(&self, mut args: Value) -> Value {
        if let Some(obj) = args.as_object_mut() {
            obj.remove("toolSummary");
        }
        args
    }

    fn max_tool_result_bytes(&self) -> Option<usize> {
        Some(9_000)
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
            if is_binary_supported(&*runtime, &self.binary_path, AGY_CHECK_ARGS, data_dir).await {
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
                .unwrap_or_else(|| agy_install_spec(data_dir, &self.binary_path));
            let login = Arc::clone(&self.login);
            let binary_path = self.binary_path.clone();
            let data_dir_owned = data_dir.to_path_buf();
            let reconnect = req.reconnect_account_id.clone();
            let install_runtime = Arc::clone(&runtime);
            self.installer
                .start(InstallRequest {
                    provider_id: PROVIDER_ID.to_owned(),
                    cli_name: "Antigravity CLI".to_owned(),
                    binary_path: self.binary_path.clone(),
                    check_args: AGY_CHECK_ARGS,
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

fn read_cached_models(account_dir: &Path) -> Option<Vec<ModelOption>> {
    let bytes = std::fs::read(account_dir.join("models.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn default_models() -> Vec<ModelOption> {
    [
        ("gemini-3-pro", "Gemini 3 Pro"),
        ("gemini-2.5-pro", "Gemini 2.5 Pro"),
        ("gemini-2.5-flash", "Gemini 2.5 Flash"),
    ]
    .into_iter()
    .map(|(id, label)| ModelOption {
        id: id.to_owned(),
        label: Some(label.to_owned()),
    })
    .collect()
}
