use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeHost {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    pub label: String,
    #[serde(default)]
    pub cpu_milli_total: u32,
    #[serde(default)]
    pub cpu_milli_free: u32,
    #[serde(default)]
    pub memory_mb_total: u64,
    #[serde(default)]
    pub memory_mb_free: u64,
    #[serde(default = "default_true")]
    pub agents_enabled: bool,
    #[serde(default)]
    pub reachable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterComputeHostReq {
    pub host: ComputeHost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterComputeHostReq {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListComputeHostsRes {
    #[serde(default)]
    pub hosts: Vec<ComputeHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetHostAgentsReq {
    pub host_id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostExecReq {
    pub host_id: String,
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostExecRes {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveWorkload {
    #[default]
    Agents,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReserveHostReq {
    pub reservation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub cpu_milli: u32,
    pub memory_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub workload: ReserveWorkload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewHostReq {
    pub reservation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReservation {
    pub reservation_id: String,
    pub host_id: String,
    pub cpu_milli: u32,
    pub memory_mb: u64,
    #[serde(default)]
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseHostReq {
    pub reservation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListReservationsRes {
    #[serde(default)]
    pub reservations: Vec<HostReservation>,
}

/// Service key of the compute-host registry (`dyna.compute-hosts`).
pub const COMPUTE_HOSTS: &str = "service.compute_hosts";
/// Service key of the SSH and local provider (`dyna.compute-host-ssh`).
pub const COMPUTE_HOST_SSH: &str = "service.compute_host.ssh";
/// Topic emitted whenever the host registry or its reservations change.
pub const COMPUTE_HOSTS_UPDATED: &str = "compute_hosts.updated";
