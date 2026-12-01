use serde::{Deserialize, Serialize};

pub const GIB: i64 = 1024 * 1024 * 1024;
pub const RUNNER_SLOTS: usize = 16;
pub const RUNNER_IMAGE: &str = "runner";
pub const NAME_PREFIX: &str = "dyna-ci-";
pub const LEASE_VARIABLE: &str = "DYNA_CI_POOL_UNTIL";

pub const SIZES: [BoxSizeName; 4] = [
    BoxSizeName::Small,
    BoxSizeName::Medium,
    BoxSizeName::Large,
    BoxSizeName::XLarge,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoxSizeName {
    Agent,
    Small,
    Medium,
    Large,
    XLarge,
}

impl BoxSizeName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::XLarge => "xlarge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxSize {
    pub name: BoxSizeName,
    pub cpus: i32,
    pub mem_bytes: i64,
    pub pids: i64,
}

pub fn box_size(name: BoxSizeName) -> BoxSize {
    match name {
        BoxSizeName::Agent => BoxSize {
            name,
            cpus: 1,
            mem_bytes: 2 * GIB,
            pids: 1024,
        },
        BoxSizeName::Small => BoxSize {
            name,
            cpus: 2,
            mem_bytes: 4 * GIB,
            pids: 2048,
        },
        BoxSizeName::Medium => BoxSize {
            name,
            cpus: 4,
            mem_bytes: 8 * GIB,
            pids: 4096,
        },
        BoxSizeName::Large => BoxSize {
            name,
            cpus: 8,
            mem_bytes: 16 * GIB,
            pids: 8192,
        },
        BoxSizeName::XLarge => BoxSize {
            name,
            cpus: 16,
            mem_bytes: 32 * GIB,
            pids: 16384,
        },
    }
}

pub fn set_name(size: BoxSizeName) -> String {
    format!("dyna-{}", size.as_str())
}

pub fn disk_request(name: BoxSizeName) -> i64 {
    match name {
        BoxSizeName::Agent => 5 * GIB,
        BoxSizeName::Small => 10 * GIB,
        BoxSizeName::Medium => 20 * GIB,
        BoxSizeName::Large => 40 * GIB,
        BoxSizeName::XLarge => 80 * GIB,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    #[default]
    Ready,
    ExecOnly,
    Draining,
    Unreachable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostHealth {
    #[default]
    Healthy,
    Degraded,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressState {
    #[default]
    Absent,
    Stopped,
    Stale,
    Current,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxState {
    #[default]
    Pending,
    Ready,
    Stopped,
    Failed,
    Deleted,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingReason {
    #[default]
    None,
    NoReadyHost,
    Cpu,
    Memory,
    Disk,
    RoomHost,
    InvalidSize,
    PoolNode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    #[default]
    Pending,
    Running,
    Stopped,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServicePendingReason {
    #[default]
    None,
    NoCpu,
    NoMemory,
    NoDisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceHold {
    pub id: String,
    pub cpu_milli: i64,
    pub mem_bytes: i64,
    pub disk_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub name: String,
    pub state: HostState,
    pub health: HostHealth,
    pub ci: bool,
    pub no_agents: bool,
    pub ci_scale: i32,
    pub cpus: i32,
    pub mem_bytes: i64,
    pub mem_used: i64,
    pub cpu_used: Option<f64>,
    pub disk_bytes: i64,
    pub disk_floor: i64,
    pub checked_at_secs: i64,
    pub rooms: Vec<String>,
    pub pool: String,
    pub assigned_box: String,
    pub problem: String,
    pub services: Vec<ServiceHold>,
}

impl HostInfo {
    pub fn service_load(&self) -> (i64, i64, i64) {
        let mut cpu = 0i64;
        let mut mem = 0i64;
        let mut disk = 0i64;
        for svc in &self.services {
            cpu += svc.cpu_milli;
            mem += svc.mem_bytes;
            disk += svc.disk_bytes;
        }
        (cpu, mem, disk)
    }

    pub fn serves_room(&self, room: &str) -> bool {
        let shared = !self.pool.is_empty() && self.assigned_box.is_empty();
        shared || self.rooms.is_empty() || self.rooms.iter().any(|r| r == room)
    }

    pub fn agents_off_for(&self, existing: Option<&BoxRecord>) -> bool {
        self.no_agents
            && existing.is_none_or(|b| {
                b.host != self.name || (b.image.is_empty() && b.slice.is_empty())
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxRecord {
    pub id: String,
    pub room: String,
    pub host: String,
    pub image: String,
    pub slice: String,
    pub size: BoxSize,
    pub state: BoxState,
    pub reason: PendingReason,
    pub placed_at_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleBox {
    pub record: BoxRecord,
    pub want_run: bool,
    pub only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRecord {
    pub id: String,
    pub room: String,
    pub host: String,
    pub state: ServiceState,
    pub reason: ServicePendingReason,
    pub cpu_milli: i64,
    pub mem_bytes: i64,
    pub disk_bytes: i64,
    pub only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolNode {
    pub name: String,
    pub max: usize,
    pub per_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRepo {
    pub repo: String,
    pub room: String,
    pub max: usize,
    pub only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runner {
    pub name: String,
    pub repo: String,
    pub id: i64,
    pub slot: usize,
    pub size: BoxSize,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSpec {
    pub name: String,
    pub image: String,
    pub config: String,
    pub repo: String,
    pub id: i64,
    pub slot: usize,
    pub size: BoxSize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerLayer {
    pub room: String,
    pub id: String,
    pub context: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerImageProblem {
    pub room: String,
    pub image: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub host: String,
    pub reason: PendingReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostHeldError {
    pub host: String,
    pub held: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScaleSetKey {
    pub repo: String,
    pub size: BoxSizeName,
}
