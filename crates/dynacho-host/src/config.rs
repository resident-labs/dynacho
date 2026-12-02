use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use dyna_agents_md::AgentsMdConfig;
use dyna_ci::CiPluginConfig;
use dyna_connect::ConnectConfig;
use dyna_context::ContextConfig;
use dyna_link::LinkConfig;
use dyna_responsibilities::CheckinsConfig;
use dyna_sharedfs::SharedFsConfig;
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
    pub connect_port: Option<u16>,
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
    pub connect: ConnectConfig,
    #[serde(default)]
    pub model_pool: ModelPoolHostConfig,
    #[serde(default)]
    pub agent_cli: AgentCliHostConfig,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomsMountPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_runtime: Option<String>,
    pub owner_utc_offset_minutes: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomsHostConfig {
    #[serde(default)]
    pub remote_runtime: Option<String>,
}

impl RoomsHostConfig {
    pub fn to_mount_payload(&self, owner_utc_offset_minutes: i32) -> RoomsMountPayload {
        RoomsMountPayload {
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
    #[serde(default)]
    pub opencode_go_root: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentCliHostConfig {
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    #[serde(default)]
    pub bind_addr: Option<String>,
    #[serde(default)]
    pub agy_binary: Option<PathBuf>,
    #[serde(default)]
    pub agy_hook_binary: Option<String>,
    #[serde(default)]
    pub vibe_binary: Option<PathBuf>,
    #[serde(default)]
    pub claude_binary: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct ServeArgs {
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub connect_port: Option<u16>,
    pub data_dir: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub token: Option<String>,
    pub safe_mode: bool,
    pub no_tunnel: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub bind_addr: SocketAddr,
    pub connect_port: Option<u16>,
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
        Ok(toml::from_str(input)?)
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
        "--connect-port" => {
            let value = next_flag_value(arg, iter)?;
            let port = value
                .parse::<u16>()
                .map_err(|e| ConfigError::InvalidArg(format!("--connect-port '{value}': {e}")))?;
            parsed.connect_port = Some(port);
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
        "--no-tunnel" => {
            parsed.no_tunnel = true;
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
        let connect_port = args
            .connect_port
            .or(file.host.connect_port)
            .filter(|&port| port > 0);
        let mut plugins = file.plugins;
        apply_connect_defaults(
            &mut plugins.connect,
            &data_dir,
            connect_port,
            args.no_tunnel,
            token.as_deref(),
        );
        Ok(Self {
            bind_addr,
            connect_port,
            data_dir,
            nacho_db_path,
            model_pool_db_path,
            plugins_dir,
            token,
            safe_mode: args.safe_mode,
            plugins,
        })
    }
}

fn apply_connect_defaults(
    connect: &mut ConnectConfig,
    data_dir: &Path,
    connect_port: Option<u16>,
    no_tunnel: bool,
    token: Option<&str>,
) {
    if connect.data_dir.is_none() {
        connect.data_dir = Some(data_dir.to_string_lossy().into_owned());
    }
    if let Some(port) = connect_port {
        connect.app_port = port;
    }
    if no_tunnel {
        connect.no_tunnel = true;
    }
    if connect.static_token.is_none() {
        connect.static_token = token.map(ToOwned::to_owned);
    }
}

pub fn validate_bind_security(addr: SocketAddr, token: Option<&str>) -> Result<(), ConfigError> {
    let has_token = token.is_some_and(|t| !t.trim().is_empty());
    if !addr.ip().is_loopback() && !has_token {
        return Err(ConfigError::NonLoopbackWithoutToken(addr));
    }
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
