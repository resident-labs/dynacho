pub mod binary;
pub mod config;
pub mod errors;
pub mod login;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_accounts_contracts::{
    AccountProvider, ModelOption, PendingSignIn, ProviderCapability, SignInCancelReq,
    SignInFinishReq, SignInStartReq,
};
use serde_json::Value;

use crate::host::{HostError, HostFuture};
use crate::manifest::{RUNTIME_ID, SERVICE};
use crate::vendor::{AcpVendor, SignInCompleted, TurnErrorKind, VendorLaunchSpec};
use crate::vibe::login::VibeLoginManager;

pub const PROVIDER_ID: &str = "mistral-vibe";

pub struct VibeVendor {
    binary_path: PathBuf,
    login: VibeLoginManager,
}

impl VibeVendor {
    pub fn new(binary_path: PathBuf) -> Self {
        Self {
            binary_path,
            login: VibeLoginManager::default(),
        }
    }
}

impl AcpVendor for VibeVendor {
    fn provider(&self) -> AccountProvider {
        AccountProvider {
            id: PROVIDER_ID.to_owned(),
            name: "Mistral Vibe".to_owned(),
            icon: "terminal".to_owned(),
            service: SERVICE.to_owned(),
            runtime_id: Some(RUNTIME_ID.to_owned()),
            capabilities: vec![ProviderCapability::Preferred],
        }
    }

    fn supports_mid_turn_steer(&self) -> bool {
        false
    }

    fn prepare_launch(
        &self,
        account_dir: &Path,
        session_cwd: &Path,
        _session_id: &str,
    ) -> Result<VendorLaunchSpec, HostError> {
        config::write_account_config(account_dir)?;
        let tmp_dir = session_cwd.parent().unwrap_or(session_cwd).join("tmp");
        config::ensure_private_dir(&tmp_dir)?;
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let env = config::build_clean_env(&base_env, account_dir, &tmp_dir);
        Ok(VendorLaunchSpec {
            program: self.binary_path.to_string_lossy().into_owned(),
            args: Vec::new(),
            env,
            clear_env: true,
        })
    }

    fn classify_error(
        &self,
        _account_dir: &Path,
        _acp_session_id: &str,
        raw_error: &str,
    ) -> TurnErrorKind {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        errors::classify_error(raw_error, None, now)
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

    fn strip_tool_args(&self, args: Value) -> Value {
        args
    }

    fn pending_signin(&self) -> Option<PendingSignIn> {
        self.login.pending()
    }

    fn signin_start<'a>(
        &'a self,
        data_dir: &'a Path,
        req: &'a SignInStartReq,
    ) -> HostFuture<'a, Result<PendingSignIn, HostError>> {
        Box::pin(async move {
            self.login
                .start_login(&self.binary_path, data_dir, req.reconnect_account_id.clone())
                .await
        })
    }

    fn signin_finish<'a>(
        &'a self,
        _data_dir: &'a Path,
        req: &'a SignInFinishReq,
    ) -> HostFuture<'a, Result<SignInCompleted, HostError>> {
        Box::pin(async move {
            let (account_id, label) = self.login.finish_login(req).await?;
            Ok(SignInCompleted {
                account_id,
                provider_id: PROVIDER_ID.to_owned(),
                label,
                identity: String::new(),
            })
        })
    }

    fn signin_cancel<'a>(
        &'a self,
        req: &'a SignInCancelReq,
    ) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.login.cancel_login(&req.attempt_id).await })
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
    ]
    .into_iter()
    .map(|(id, label)| ModelOption {
        id: id.to_owned(),
        label: Some(label.to_owned()),
    })
    .collect()
}
