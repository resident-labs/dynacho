use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use dyna_agents_md_plugin::AgentsMdConfig;
use dyna_checkins_plugin::CheckinsConfig;
use dyna_ci_plugin::CiPluginConfig;
use dyna_context_plugin::ContextConfig;
use dyna_link_plugin::LinkConfig;
use dyna_sharedfs::SharedFsConfig;
use nacho_contracts::llm::{ModelConfig, ReasoningEffort};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const DEFAULT_PORT: u16 = 7420;
pub const TOKEN_ENV_VAR: &str = "NACHO_API_TOKEN";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse TOML config: {0}")]
    ParseToml(#[from] toml::de::Error),
    #[error("invalid bind address '{0}': {1}")]
    InvalidBind(String, std::net::AddrParseError),
    #[error("invalid CLI argument: {0}")]
    InvalidArg(String),
    #[error("refusing to bind non-loopback address {0} without a non-empty bearer token")]
    NonLoopbackWithoutToken(SocketAddr),
    #[error("invalid rooms.model_config: provider and model must both be non-empty")]
    InvalidModelConfig,
    #[error("inline api_key in TOML is not allowed; use api_key_env instead")]
    InlineApiKeyNotAllowed,
    #[error("invalid rooms.model_config.api_key_env: environment variable name must be non-empty")]
    InvalidApiKeyEnv,
    #[error(
        "environment variable '{0}' referenced by rooms.model_config.api_key_env is unset or empty"
    )]
    MissingApiKeyEnv(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostFileConfig {
    #[serde(default)]
    pub host: HostSection,
    #[serde(default)]
    pub plugins: PluginsConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostSection {
    #[serde(default)]
    pub bind: Option<String>,
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginsConfig {
    #[serde(default)]
    pub link: LinkConfig,
    #[serde(default)]
    pub rooms: RoomsHostConfig,
    #[serde(default)]
    pub checkins: CheckinsConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub agents_md: AgentsMdConfig,
    #[serde(default)]
    pub sharedfs: SharedFsConfig,
    #[serde(default)]
    pub runtime_podman: Option<PodmanRuntimeHostConfig>,
    #[serde(default)]
    pub ci: CiPluginConfig,
    #[serde(default)]
    pub model_pool: ModelPoolHostConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomsModelConfig {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl RoomsModelConfig {
    pub fn to_model_config(&self) -> ModelConfig {
        ModelConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            max_tokens: self.max_tokens,
            reasoning_effort: self.reasoning_effort,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomsMountPayload {
    pub model_config: Option<ModelConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_runtime: Option<String>,
    pub owner_utc_offset_minutes: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomsHostConfig {
    #[serde(default)]
    pub model_config: Option<RoomsModelConfig>,
    #[serde(default)]
    pub remote_runtime: Option<String>,
}

impl RoomsHostConfig {
    pub fn to_mount_payload(&self, owner_utc_offset_minutes: i32) -> RoomsMountPayload {
        RoomsMountPayload {
            model_config: self
                .model_config
                .as_ref()
                .map(RoomsModelConfig::to_model_config),
            remote_runtime: self.remote_runtime.clone(),
            owner_utc_offset_minutes,
        }
    }
}

fn default_podman_image() -> String {
    "localhost/nacho-box:latest".to_owned()
}

fn default_podman_cpu_milli() -> u32 {
    2000
}

fn default_podman_memory_mb() -> u64 {
    4096
}

fn default_podman_pids_limit() -> u32 {
    512
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodmanRuntimeHostConfig {
    #[serde(default = "default_podman_image")]
    pub image: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default = "default_podman_cpu_milli")]
    pub cpu_milli: u32,
    #[serde(default = "default_podman_memory_mb")]
    pub memory_mb: u64,
    #[serde(default = "default_podman_pids_limit")]
    pub pids_limit: u32,
}

impl Default for PodmanRuntimeHostConfig {
    fn default() -> Self {
        Self {
            image: default_podman_image(),
            host_id: None,
            cpu_milli: default_podman_cpu_milli(),
            memory_mb: default_podman_memory_mb(),
            pids_limit: default_podman_pids_limit(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelPoolHostConfig {
    #[serde(default)]
    pub db_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct ServeArgs {
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub data_dir: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub token: Option<String>,
    pub safe_mode: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub bind_addr: SocketAddr,
    pub data_dir: PathBuf,
    pub nacho_db_path: PathBuf,
    pub model_pool_db_path: PathBuf,
    pub plugins_dir: PathBuf,
    pub token: Option<String>,
    pub safe_mode: bool,
    pub plugins: PluginsConfig,
}

impl HostFileConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(input)?;
        validate_model_config(cfg.plugins.rooms.model_config.as_ref())?;
        Ok(cfg)
    }

    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&raw)
    }
}

impl ServeArgs {
    pub fn parse(args: &[String]) -> Result<Self, ConfigError> {
        let mut parsed = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            apply_cli_flag(&mut parsed, arg, &mut iter)?;
        }
        Ok(parsed)
    }
}

fn apply_cli_flag<'a>(
    parsed: &mut ServeArgs,
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
) -> Result<(), ConfigError> {
    match arg {
        "--host" => {
            let value = next_flag_value(arg, iter)?;
            let ip = value
                .parse::<IpAddr>()
                .map_err(|e| ConfigError::InvalidArg(format!("--host '{value}': {e}")))?;
            parsed.host = Some(ip);
        }
        "--port" => {
            let value = next_flag_value(arg, iter)?;
            let port = value
                .parse::<u16>()
                .map_err(|e| ConfigError::InvalidArg(format!("--port '{value}': {e}")))?;
            parsed.port = Some(port);
        }
        "--data-dir" => {
            parsed.data_dir = Some(PathBuf::from(next_flag_value(arg, iter)?));
        }
        "--config" => {
            parsed.config = Some(PathBuf::from(next_flag_value(arg, iter)?));
        }
        "--token" => {
            parsed.token = Some(next_flag_value(arg, iter)?.to_owned());
        }
        "--safe-mode" => {
            parsed.safe_mode = true;
        }
        other => {
            return Err(ConfigError::InvalidArg(format!("unknown option: {other}")));
        }
    }
    Ok(())
}

fn next_flag_value<'a>(
    flag: &str,
    iter: &mut impl Iterator<Item = &'a String>,
) -> Result<&'a str, ConfigError> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| ConfigError::InvalidArg(format!("{flag} requires a value")))
}

impl ResolvedConfig {
    pub fn resolve(
        args: &ServeArgs,
        file: HostFileConfig,
        env_token: Option<String>,
    ) -> Result<Self, ConfigError> {
        Self::resolve_with_env(args, file, env_token, |name| std::env::var(name).ok())
    }

    pub fn resolve_with_env<F>(
        args: &ServeArgs,
        mut file: HostFileConfig,
        env_token: Option<String>,
        env_lookup: F,
    ) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        validate_model_config(file.plugins.rooms.model_config.as_ref())?;
        resolve_model_api_key(file.plugins.rooms.model_config.as_mut(), &env_lookup)?;
        let base_addr = match file.host.bind.as_deref() {
            Some(raw) => raw
                .parse::<SocketAddr>()
                .map_err(|e| ConfigError::InvalidBind(raw.to_owned(), e))?,
            None => SocketAddr::new(DEFAULT_HOST, DEFAULT_PORT),
        };
        let ip = args.host.unwrap_or_else(|| base_addr.ip());
        let port = args.port.unwrap_or_else(|| base_addr.port());
        let bind_addr = SocketAddr::new(ip, port);
        let token = resolve_token(args.token.as_deref(), env_token.as_deref());
        validate_bind_security(bind_addr, token.as_deref())?;
        let data_dir = args
            .data_dir
            .clone()
            .or(file.host.data_dir)
            .unwrap_or_else(default_data_dir);
        let nacho_db_path = data_dir.join("nacho.sqlite");
        let plugins_dir = file
            .host
            .plugins_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("plugins"));
        let model_pool_db_path = file
            .plugins
            .model_pool
            .db_path
            .clone()
            .unwrap_or_else(|| data_dir.join("model-pool.sqlite"));
        Ok(Self {
            bind_addr,
            data_dir,
            nacho_db_path,
            model_pool_db_path,
            plugins_dir,
            token,
            safe_mode: args.safe_mode,
            plugins: file.plugins,
        })
    }
}

pub fn validate_bind_security(addr: SocketAddr, token: Option<&str>) -> Result<(), ConfigError> {
    let has_token = token.is_some_and(|t| !t.trim().is_empty());
    if !addr.ip().is_loopback() && !has_token {
        return Err(ConfigError::NonLoopbackWithoutToken(addr));
    }
    Ok(())
}

fn validate_model_config(model_config: Option<&RoomsModelConfig>) -> Result<(), ConfigError> {
    let Some(mc) = model_config else {
        return Ok(());
    };
    if mc.provider.trim().is_empty() || mc.model.trim().is_empty() {
        return Err(ConfigError::InvalidModelConfig);
    }
    if mc.api_key.is_some() {
        return Err(ConfigError::InlineApiKeyNotAllowed);
    }
    if mc
        .api_key_env
        .as_deref()
        .is_some_and(|v| v.trim().is_empty())
    {
        return Err(ConfigError::InvalidApiKeyEnv);
    }
    Ok(())
}

fn resolve_model_api_key<F>(
    model_config: Option<&mut RoomsModelConfig>,
    env_lookup: &F,
) -> Result<(), ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(mc) = model_config else {
        return Ok(());
    };
    let Some(var_name) = mc.api_key_env.as_deref().map(str::trim) else {
        return Ok(());
    };
    let value = env_lookup(var_name)
        .and_then(|raw| non_empty_trimmed(&raw))
        .ok_or_else(|| ConfigError::MissingApiKeyEnv(var_name.to_owned()))?;
    mc.api_key = Some(value);
    Ok(())
}

fn resolve_token(cli_token: Option<&str>, env_token: Option<&str>) -> Option<String> {
    cli_token
        .and_then(non_empty_trimmed)
        .or_else(|| env_token.and_then(non_empty_trimmed))
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("dynacho");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/state/dynacho");
    }
    PathBuf::from(".dynacho")
}
