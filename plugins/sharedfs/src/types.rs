use serde::{Deserialize, Serialize};

fn default_binary() -> String {
    "dynacho-sharefs".to_owned()
}

fn default_server_root() -> String {
    "/var/lib/dynacho/sharedfs".to_owned()
}

fn default_server_socket() -> String {
    "/tmp/dynacho-share-server.sock".to_owned()
}

fn default_remote_mount_dir() -> String {
    "/tmp/dynacho-sharefs/mount".to_owned()
}

fn default_remote_cache_dir() -> String {
    "/tmp/dynacho-sharefs/cache".to_owned()
}

fn default_remote_socket() -> String {
    "/tmp/dynacho-sharefs/server.sock".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFsConfig {
    #[serde(default = "default_binary")]
    pub local_binary: String,
    #[serde(default = "default_binary")]
    pub remote_binary: String,
    #[serde(default = "default_server_root")]
    pub server_root: String,
    #[serde(default = "default_server_socket")]
    pub server_socket: String,
    #[serde(default = "default_remote_mount_dir")]
    pub remote_mount_dir: String,
    #[serde(default = "default_remote_cache_dir")]
    pub remote_cache_dir: String,
    #[serde(default = "default_remote_socket")]
    pub remote_socket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webdav_base_url: Option<String>,
}

impl Default for SharedFsConfig {
    fn default() -> Self {
        Self {
            local_binary: default_binary(),
            remote_binary: default_binary(),
            server_root: default_server_root(),
            server_socket: default_server_socket(),
            remote_mount_dir: default_remote_mount_dir(),
            remote_cache_dir: default_remote_cache_dir(),
            remote_socket: default_remote_socket(),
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
