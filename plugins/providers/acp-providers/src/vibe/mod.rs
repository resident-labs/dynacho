pub mod binary;
pub mod budget;
pub mod config;
pub mod errors;
pub mod login;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, ProviderCapability, SignInCancelReq,
    SignInFinishReq, SignInStartReq,
};
use runtime_process::ProcessRuntime;
use serde_json::Value;

use crate::host::{HostError, HostFuture};
use crate::installer::{
    InstallManager, InstallRequest, InstallSpec, UiNotifier, VIBE_CHECK_ARGS, is_binary_supported,
    vibe_install_spec,
};
use crate::manifest::{RUNTIME_ID, SERVICE};
use crate::vendor::{AcpVendor, LaunchContext, SignInCompleted, TurnErrorKind, VendorLaunchSpec};
use crate::vibe::login::VibeLoginManager;

pub const PROVIDER_ID: &str = "mistral-vibe";
const MISTRAL_ICON: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><rect x="4.5" y="4.5" width="3" height="3"/><rect x="16.5" y="4.5" width="3" height="3"/><rect x="4.5" y="7.5" width="6" height="3"/><rect x="13.5" y="7.5" width="6" height="3"/><rect x="4.5" y="10.5" width="15" height="3"/><rect x="4.5" y="13.5" width="3" height="3"/><rect x="10.5" y="13.5" width="3" height="3"/><rect x="16.5" y="13.5" width="3" height="3"/><rect x="1.5" y="16.5" width="9" height="3"/><rect x="13.5" y="16.5" width="9" height="3"/></svg>"#;

pub struct VibeVendor {
    binary_path: PathBuf,
    login: Arc<VibeLoginManager>,
    installer: InstallManager,
    install_override: Option<InstallSpec>,
}

impl VibeVendor {
    pub fn new(binary_path: PathBuf) -> Self {
        Self {
            binary_path,
            login: Arc::new(VibeLoginManager::default()),
            installer: InstallManager::default(),
            install_override: None,
        }
    }

    pub fn with_install_spec(mut self, spec: InstallSpec) -> Self {
        self.install_override = Some(spec);
        self
    }
}

impl AcpVendor for VibeVendor {
    fn provider(&self) -> AccountProvider {
        AccountProvider {
            id: PROVIDER_ID.to_owned(),
            name: "Mistral Vibe".to_owned(),
            icon: MISTRAL_ICON.to_owned(),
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
        "Mistral Vibe"
    }

    fn binary_path(&self) -> Option<&Path> {
        Some(self.binary_path.as_path())
    }

    fn credentials_missing(&self, account_dir: &Path) -> bool {
        !account_dir.join(".env").is_file()
    }

    fn supports_mid_turn_steer(&self) -> bool {
        false
    }

    fn prepare_launch(&self, ctx: &LaunchContext<'_>) -> Result<VendorLaunchSpec, HostError> {
        let allowed_servers = crate::mcp::allowed_mcp_server_names(ctx.mcp_servers);
        config::write_account_config(ctx.account_dir, &allowed_servers)?;
        let _ = config::write_session_agent(
            ctx.account_dir,
            ctx.session_id,
            ctx.system_prompt,
            &allowed_servers,
        )?;
        let tmp_dir = ctx
            .session_cwd
            .parent()
            .unwrap_or(ctx.session_cwd)
            .join("tmp");
        config::ensure_private_dir(&tmp_dir)?;
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let env = config::build_clean_env(&base_env, ctx.account_dir, &tmp_dir);
        Ok(VendorLaunchSpec {
            program: self.binary_path.to_string_lossy().into_owned(),
            args: Vec::new(),
            env,
            clear_env: true,
        })
    }

    fn local_mcp_launch_url(&self, url: &str, codemode: bool) -> Option<String> {
        let catalog = if codemode { "codemode" } else { "ordinary" };
        Some(format!("{url}?catalog={catalog}"))
    }

    fn classify_error(
        &self,
        _account_dir: &Path,
        _acp_session_id: &str,
        error: &HostError,
        _now_secs: i64,
    ) -> TurnErrorKind {
        errors::classify_error(error)
    }

    fn list_models(&self, account_dir: Option<&Path>) -> Vec<ModelOption> {
        if let Some(dir) = account_dir
            && let Some(models) = read_cached_catalog(dir)
            && !models.is_empty()
        {
            return models;
        }
        default_models()
    }

    fn system_prompt_meta(&self, _system_prompt: &str) -> Option<Value> {
        None
    }

    fn session_agent(&self, session_id: &str) -> Option<String> {
        Some(config::session_agent_name(session_id))
    }

    fn strip_tool_args(&self, args: Value) -> Value {
        args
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
            if is_binary_supported(&*runtime, &self.binary_path, VIBE_CHECK_ARGS, data_dir).await {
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
                .unwrap_or_else(|| vibe_install_spec(data_dir, &self.binary_path));
            let login = Arc::clone(&self.login);
            let binary_path = self.binary_path.clone();
            let data_dir_owned = data_dir.to_path_buf();
            let reconnect = req.reconnect_account_id.clone();
            let install_runtime = Arc::clone(&runtime);
            self.installer
                .start(InstallRequest {
                    provider_id: PROVIDER_ID.to_owned(),
                    cli_name: "Mistral Vibe CLI".to_owned(),
                    binary_path: self.binary_path.clone(),
                    check_args: VIBE_CHECK_ARGS,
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
        _data_dir: &'a Path,
        req: &'a SignInFinishReq,
    ) -> HostFuture<'a, Result<SignInCompleted, HostError>> {
        Box::pin(async move {
            let (account_id, label, identity) = self.login.finish_login(req).await?;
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

fn read_cached_catalog(root: &Path) -> Option<Vec<ModelOption>> {
    let mut best: Option<(i64, Vec<ModelOption>)> = None;
    for path in catalog_cache_paths(root) {
        let Some((ts, models)) = parse_catalog_file(&path) else {
            continue;
        };
        if !models.is_empty() && best.as_ref().is_none_or(|(prev, _)| ts >= *prev) {
            best = Some((ts, models));
        }
    }
    best.map(|(_, models)| models)
}

fn catalog_cache_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.join("model_catalog_cache.json")];
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("model_catalog_cache.json");
            if candidate.is_file() {
                paths.push(candidate);
            }
        }
    }
    paths
}

fn parse_catalog_file(path: &Path) -> Option<(i64, Vec<ModelOption>)> {
    let bytes = std::fs::read(path).ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    if let Some(list) = parsed
        .as_array()
        .or_else(|| parsed.get("models").and_then(Value::as_array))
    {
        return Some((0, decode_model_list(list)));
    }
    let map = parsed.as_object()?;
    let mut best: Option<(i64, Vec<ModelOption>)> = None;
    for entry in map.values() {
        let ts = entry
            .get("stored_at_timestamp")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(list) = entry
            .get("payload")
            .and_then(|p| p.get("models"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let models = decode_model_list(list);
        if !models.is_empty() && best.as_ref().is_none_or(|(prev, _)| ts >= *prev) {
            best = Some((ts, models));
        }
    }
    best
}

fn decode_model_list(list: &[Value]) -> Vec<ModelOption> {
    list.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let label = item
                .get("label")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(ModelOption {
                id: id.to_owned(),
                label,
            })
        })
        .collect()
}

fn default_models() -> Vec<ModelOption> {
    [
        ("mistral-large-4-0", "Mistral Large 4"),
        ("mistral-medium-3.5", "Mistral Medium 3.5"),
        ("deepseek-v4-1-flash-1017", "DeepSeek V4.1 Flash 1017"),
    ]
    .into_iter()
    .map(|(id, label)| ModelOption {
        id: id.to_owned(),
        label: Some(label.to_owned()),
    })
    .collect()
}
