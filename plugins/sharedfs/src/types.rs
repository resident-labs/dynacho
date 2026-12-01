use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn default_binary() -> String {
    "dynacho-sharefs".to_owned()
}

fn default_server_root() -> String {
    "/var/lib/dynacho/sharedfs".to_owned()
}

pub fn instance_id(server_root: &str) -> String {
    let trimmed = server_root.trim_end_matches('/');
    let key = if trimmed.is_empty() { "/" } else { trimmed };
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(12);
    for byte in &digest[..6] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn default_server_socket(id: &str) -> String {
    format!("/tmp/dynacho-share-server-{id}.sock")
}

fn default_remote_mount_dir(id: &str) -> String {
    format!("/tmp/dynacho-sharefs-{id}/mount")
}

fn default_remote_cache_dir(id: &str) -> String {
    format!("/tmp/dynacho-sharefs-{id}/cache")
}

fn default_remote_socket(id: &str) -> String {
    format!("/tmp/dynacho-sharefs-{id}/server.sock")
}

#[derive(Deserialize)]
struct RawSharedFsConfig {
    #[serde(default = "default_binary")]
    local_binary: String,
    #[serde(default = "default_binary")]
    remote_binary: String,
    #[serde(default = "default_server_root")]
    server_root: String,
    #[serde(default)]
    server_socket: Option<String>,
    #[serde(default)]
    remote_mount_dir: Option<String>,
    #[serde(default)]
    remote_cache_dir: Option<String>,
    #[serde(default)]
    remote_socket: Option<String>,
    #[serde(default)]
    webdav_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawSharedFsConfig")]
pub struct SharedFsConfig {
    pub local_binary: String,
    pub remote_binary: String,
    pub server_root: String,
    pub server_socket: String,
    pub remote_mount_dir: String,
    pub remote_cache_dir: String,
    pub remote_socket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webdav_base_url: Option<String>,
}

impl SharedFsConfig {
    pub fn instance_id(&self) -> String {
        instance_id(&self.server_root)
    }
}

impl From<RawSharedFsConfig> for SharedFsConfig {
    fn from(raw: RawSharedFsConfig) -> Self {
        let id = instance_id(&raw.server_root);
        Self {
            local_binary: raw.local_binary,
            remote_binary: raw.remote_binary,
            server_root: raw.server_root,
            server_socket: raw
                .server_socket
                .unwrap_or_else(|| default_server_socket(&id)),
            remote_mount_dir: raw
                .remote_mount_dir
                .unwrap_or_else(|| default_remote_mount_dir(&id)),
            remote_cache_dir: raw
                .remote_cache_dir
                .unwrap_or_else(|| default_remote_cache_dir(&id)),
            remote_socket: raw
                .remote_socket
                .unwrap_or_else(|| default_remote_socket(&id)),
            webdav_base_url: raw.webdav_base_url,
        }
    }
}

impl Default for SharedFsConfig {
    fn default() -> Self {
        let server_root = default_server_root();
        let id = instance_id(&server_root);
        Self {
            local_binary: default_binary(),
            remote_binary: default_binary(),
            server_root,
            server_socket: default_server_socket(&id),
            remote_mount_dir: default_remote_mount_dir(&id),
            remote_cache_dir: default_remote_cache_dir(&id),
            remote_socket: default_remote_socket(&id),
            webdav_base_url: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignReq {
    pub session_id: String,
    pub folder_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignRes {
    pub session_id: String,
    pub folder_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathForReq {
    pub session_id: String,
    pub host_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathForRes {
    pub host_path: String,
    pub container_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webdav_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatHostReq {
    pub host_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatHostRes {
    pub host_id: String,
    pub healthy: bool,
    pub repaired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodmanMountState {
    Verified,
    NotApplicable,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMountStatus {
    pub host_id: String,
    pub forward_active: bool,
    pub mount_active: bool,
    pub podman_state: PodmanMountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusRes {
    pub server_active: bool,
    pub server_socket: String,
    pub hosts: Vec<HostMountStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallRes {
    pub instance_id: String,
    pub server_stopped: bool,
    pub hosts_torn_down: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}
