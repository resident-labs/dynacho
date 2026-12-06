use std::collections::BTreeMap;

use nacho_contracts::compute::ComputeState;
use serde::{Deserialize, Serialize};

use crate::api::IncusRuntimeConfig;
use crate::client::{self, IncusInstance, percent_encode};
use crate::compute::map_incus_status;
use crate::host::{Host, HostError};
use crate::manifest::{CLUSTER_SNAPSHOT_KEY, NAMESPACE};
use crate::store;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NodeRole {
    Leader,
    Database,
    Standby,
    Member,
}

impl NodeRole {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Database => "database",
            Self::Standby => "standby",
            Self::Member => "member",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClusterNodeStats {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub message: String,
    pub role: NodeRole,
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub cpu_cores: u32,
    #[serde(default)]
    pub memory_used_bytes: u64,
    #[serde(default)]
    pub memory_total_bytes: u64,
    #[serde(default)]
    pub active_containers: u32,
}

impl ClusterNodeStats {
    pub(crate) fn is_online(&self) -> bool {
        self.status.trim().eq_ignore_ascii_case("online")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct ClusterSnapshot {
    #[serde(default)]
    pub nodes: Vec<ClusterNodeStats>,
    #[serde(default)]
    pub online_nodes: u32,
    #[serde(default)]
    pub running_instances: u32,
    #[serde(default)]
    pub fetched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawClusterMember {
    #[serde(default)]
    server_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    architecture: String,
}

#[derive(Debug, Default, Deserialize)]
struct RawResources {
    #[serde(default)]
    cpu: RawCpu,
    #[serde(default)]
    memory: RawMemory,
}

#[derive(Debug, Default, Deserialize)]
struct RawCpu {
    #[serde(default)]
    total: u64,
    #[serde(default)]
    architecture: String,
}

#[derive(Debug, Default, Deserialize)]
struct RawMemory {
    #[serde(default)]
    used: u64,
    #[serde(default)]
    total: u64,
}

#[derive(Debug, Default, Deserialize)]
struct RawMemberState {
    #[serde(default)]
    sysinfo: RawSysinfo,
}

#[derive(Debug, Default, Deserialize)]
struct RawSysinfo {
    #[serde(default)]
    total_ram: u64,
    #[serde(default)]
    free_ram: u64,
}

#[derive(Debug, Default, Deserialize)]
struct RawServerInfo {
    #[serde(default)]
    environment: RawServerEnv,
}

#[derive(Debug, Default, Deserialize)]
struct RawServerEnv {
    #[serde(default)]
    server_name: String,
    #[serde(default)]
    architecture: String,
}

pub(crate) async fn load_snapshot<H: Host>(
    host: &H,
) -> Result<Option<ClusterSnapshot>, HostError> {
    store::get(host, NAMESPACE, CLUSTER_SNAPSHOT_KEY).await
}

pub(crate) async fn save_snapshot<H: Host>(
    host: &H,
    snapshot: &ClusterSnapshot,
) -> Result<(), HostError> {
    store::put(host, NAMESPACE, CLUSTER_SNAPSHOT_KEY, snapshot).await
}

pub(crate) async fn clear_snapshot<H: Host>(host: &H) {
    let _ = store::delete(host, NAMESPACE, CLUSTER_SNAPSHOT_KEY).await;
}

pub(crate) async fn fetch_snapshot<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
) -> Result<ClusterSnapshot, HostError> {
    let members = fetch_members_or_standalone(host, config).await?;
    let instances = client::list_instances(host, config).await?;
    let (counts, total_running) = count_running_instances(&instances);
    let single_node = members.len() == 1;
    let mut nodes = Vec::with_capacity(members.len());
    for member in members {
        let active_containers = if single_node {
            total_running
        } else {
            counts.get(&member.server_name).copied().unwrap_or(0)
        };
        nodes.push(build_node_stats(host, config, member, active_containers, single_node).await);
    }
    nodes.sort_by(|left, right| {
        left.role
            .cmp(&right.role)
            .then_with(|| left.name.cmp(&right.name))
    });
    let online_nodes = u32::try_from(nodes.iter().filter(|node| node.is_online()).count())
        .unwrap_or(u32::MAX);
    Ok(ClusterSnapshot {
        nodes,
        online_nodes,
        running_instances: total_running,
        fetched_at_ms: host.now_ms(),
        error: None,
    })
}

async fn fetch_members_or_standalone<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
) -> Result<Vec<RawClusterMember>, HostError> {
    match client::get_json_optional(host, config, "/1.0/cluster/members?recursion=1").await {
        Ok(Some(meta)) => {
            let members: Vec<RawClusterMember> = serde_json::from_value(meta)
                .map_err(|err| HostError::new("incus_decode", err.to_string()))?;
            if !members.is_empty() {
                return Ok(members);
            }
            Ok(vec![fetch_standalone_member(host, config).await?])
        }
        Ok(None) => Ok(vec![fetch_standalone_member(host, config).await?]),
        Err(err) if is_not_clustered_error(&err) => {
            Ok(vec![fetch_standalone_member(host, config).await?])
        }
        Err(err) => Err(err),
    }
}

async fn fetch_standalone_member<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
) -> Result<RawClusterMember, HostError> {
    let meta = client::get_json(host, config, "/1.0").await?;
    let info: RawServerInfo = serde_json::from_value(meta).unwrap_or_default();
    let name = if info.environment.server_name.trim().is_empty() {
        "incus".to_owned()
    } else {
        info.environment.server_name
    };
    Ok(RawClusterMember {
        server_name: name,
        status: "Online".to_owned(),
        message: String::new(),
        database: false,
        roles: Vec::new(),
        architecture: info.environment.architecture,
    })
}

async fn build_node_stats<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    member: RawClusterMember,
    active_containers: u32,
    single_node: bool,
) -> ClusterNodeStats {
    let role = derive_role(&member);
    let online = member.status.trim().eq_ignore_ascii_case("online");
    let (cpu_cores, mem_used, mem_total, res_arch) = if online {
        fetch_node_resources(host, config, &member.server_name, single_node).await
    } else {
        (0, 0, 0, String::new())
    };
    let architecture = if member.architecture.trim().is_empty() {
        res_arch
    } else {
        member.architecture
    };
    ClusterNodeStats {
        name: member.server_name,
        status: member.status,
        message: member.message,
        role,
        architecture,
        cpu_cores,
        memory_used_bytes: mem_used,
        memory_total_bytes: mem_total,
        active_containers,
    }
}

async fn fetch_node_resources<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    server_name: &str,
    single_node: bool,
) -> (u32, u64, u64, String) {
    let res_path = if single_node {
        "/1.0/resources".to_owned()
    } else {
        format!("/1.0/resources?target={}", percent_encode(server_name))
    };
    let resources = client::get_json_optional(host, config, &res_path)
        .await
        .ok()
        .flatten()
        .and_then(|meta| serde_json::from_value::<RawResources>(meta).ok())
        .unwrap_or_default();
    let cpu_cores = u32::try_from(resources.cpu.total).unwrap_or(u32::MAX);
    if resources.memory.total > 0 {
        return (
            cpu_cores,
            resources.memory.used,
            resources.memory.total,
            resources.cpu.architecture,
        );
    }
    let state_path = format!(
        "/1.0/cluster/members/{}/state",
        percent_encode(server_name)
    );
    let state = client::get_json_optional(host, config, &state_path)
        .await
        .ok()
        .flatten()
        .and_then(|meta| serde_json::from_value::<RawMemberState>(meta).ok())
        .unwrap_or_default();
    let total = state.sysinfo.total_ram;
    let used = total.saturating_sub(state.sysinfo.free_ram);
    (cpu_cores, used, total, resources.cpu.architecture)
}

fn count_running_instances(instances: &[IncusInstance]) -> (BTreeMap<String, u32>, u32) {
    let mut by_location = BTreeMap::new();
    let mut total = 0u32;
    for inst in instances {
        if map_incus_status(&inst.status) != ComputeState::Awake {
            continue;
        }
        total = total.saturating_add(1);
        let loc = inst.location.trim();
        if !loc.is_empty() && loc != "none" {
            let entry = by_location.entry(loc.to_owned()).or_insert(0u32);
            *entry = entry.saturating_add(1);
        }
    }
    (by_location, total)
}

fn derive_role(member: &RawClusterMember) -> NodeRole {
    if member
        .roles
        .iter()
        .any(|r| r.eq_ignore_ascii_case("database-leader"))
    {
        return NodeRole::Leader;
    }
    if member
        .roles
        .iter()
        .any(|r| r.eq_ignore_ascii_case("database-standby"))
    {
        return NodeRole::Standby;
    }
    if member.database
        || member
            .roles
            .iter()
            .any(|r| r.eq_ignore_ascii_case("database"))
    {
        return NodeRole::Database;
    }
    NodeRole::Member
}

fn is_not_clustered_error(err: &HostError) -> bool {
    let lower = err.message.to_ascii_lowercase();
    lower.contains("not part of a cluster")
        || lower.contains("isn't part of a cluster")
        || lower.contains("not clustered")
}
