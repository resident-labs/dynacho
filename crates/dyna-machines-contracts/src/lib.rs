#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

pub const MACHINES_SERVICE: &str = "service.machines";
pub const TOPIC_MACHINES_UPDATED: &str = "machines.updated";
pub const TOPIC_BOX_LIFECYCLE: &str = "dyna.machines.box_lifecycle";

pub const METHOD_ENROLL: &str = "enroll";
pub const METHOD_LIST: &str = "list";
pub const METHOD_GET: &str = "get";
pub const METHOD_SET_STATE: &str = "set_state";
pub const METHOD_REMOVE: &str = "remove";
pub const METHOD_PROBE: &str = "probe";
pub const METHOD_EXEC_SHELL: &str = "exec_shell";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshProfile {
    pub destination: String,
    pub port: u16,
    pub user: String,
    pub identity_file: String,
    pub host_key: String,
}

impl SshProfile {
    pub fn expected_peer(&self) -> ExpectedPeer {
        ExpectedPeer {
            destination: self.destination.clone(),
            port: self.port,
            user: self.user.clone(),
            host_key: self.host_key.clone(),
        }
    }

    pub fn matches_peer(&self, peer: &ExpectedPeer) -> bool {
        self.destination == peer.destination
            && self.port == peer.port
            && self.user == peer.user
            && self.host_key == peer.host_key
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineState {
    #[default]
    Active,
    Draining,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub enrollment_id: String,
    pub slug: String,
    pub label: String,
    pub state: MachineState,
    pub exec_ssh: SshProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineProbe {
    pub reachable: bool,
    pub checked_at_ms: i64,
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb_free: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineView {
    pub record: MachineRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<MachineProbe>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollMachineReq {
    pub slug: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<MachineState>,
    pub exec_ssh: SshProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollMachineRes {
    pub record: MachineRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetMachineReq {
    pub enrollment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GetMachineRes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListMachinesRes {
    #[serde(default)]
    pub machines: Vec<MachineView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMachineStateReq {
    pub enrollment_id: String,
    pub state: MachineState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveMachineReq {
    pub enrollment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeMachineReq {
    pub enrollment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeMachineRes {
    pub probe: MachineProbe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedPeer {
    pub destination: String,
    pub port: u16,
    pub user: String,
    pub host_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    Done,
    Failed,
    UnknownInterrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecShellReq {
    pub enrollment_id: String,
    pub expected_peer: ExpectedPeer,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecShellRes {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub status: ExecStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxLifecycle {
    Started,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxLifecycleEvent {
    pub session_id: String,
    pub change: BoxLifecycle,
}
