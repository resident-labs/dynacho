use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_ci_core::{
    BoxFuture, CiError, CiRepo, CiStore, GIB, HostHealth, HostInfo, HostState, LifecycleBox,
    PoolNode, ServiceRecord, disk_floor,
};
use dyna_compute_hosts_contracts::ListComputeHostsRes;
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{KEY_HOSTS, KEY_REPOS, NAMESPACE};

pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CiRepoConfig {
    pub repo: String,
    pub room: String,
    #[serde(default)]
    pub max_runners: usize,
    #[serde(default)]
    pub only_hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostCiConfig {
    pub ci_enabled: bool,
    #[serde(default = "default_ci_scale")]
    pub ci_scale: i32,
}

fn default_ci_scale() -> i32 {
    1
}

pub(crate) async fn get_versioned<H, T>(host: &H, key: &str) -> Result<(Option<T>, u64), HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let val = res
        .value
        .map(|v| {
            serde_json::from_value(v)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))
        })
        .transpose()?;
    Ok((val, res.version))
}

pub(crate) async fn cas_put<H, T>(
    host: &H,
    key: &str,
    value: &T,
    expected_version: u64,
) -> Result<bool, HostError>
where
    H: Host + ?Sized,
    T: Serialize,
{
    let req = KvBatchReq {
        ops: vec![KvBatchOp::Put {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
            value: encode(value)?,
            expected_version: Some(expected_version),
        }],
    };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("dyna.ci.{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
}

pub(crate) async fn load_repos<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, CiRepoConfig>, u64), HostError> {
    let (val, ver) = get_versioned(host, KEY_REPOS).await?;
    Ok((val.unwrap_or_default(), ver))
}

pub(crate) async fn load_hosts<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, HostCiConfig>, u64), HostError> {
    let (val, ver) = get_versioned(host, KEY_HOSTS).await?;
    Ok((val.unwrap_or_default(), ver))
}

pub(crate) struct PluginCiStore {
    host: Arc<dyn Host>,
    admission: Arc<tokio::sync::Mutex<()>>,
}

impl PluginCiStore {
    pub(crate) fn new(host: Arc<dyn Host>) -> Self {
        Self {
            host,
            admission: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

impl CiStore for PluginCiStore {
    fn lock_admission<'a>(&'a self) -> BoxFuture<'a, Box<dyn Send + 'a>> {
        let mu = Arc::clone(&self.admission);
        Box::pin(async move {
            let guard = mu.lock_owned().await;
            Box::new(guard) as Box<dyn Send>
        })
    }

    fn ci_repos<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CiRepo>, CiError>> {
        Box::pin(async move {
            let (repos, _) = load_repos(self.host.as_ref())
                .await
                .map_err(|e| CiError::Other(e.message))?;
            Ok(repos
                .into_values()
                .map(|r| CiRepo {
                    repo: r.repo,
                    room: r.room,
                    max: r.max_runners,
                    only: r.only_hosts,
                })
                .collect())
        })
    }

    fn hosts<'a>(&'a self) -> BoxFuture<'a, Result<Vec<HostInfo>, CiError>> {
        Box::pin(async move {
            let (ci_cfg, _) = load_hosts(self.host.as_ref())
                .await
                .map_err(|e| CiError::Other(e.message))?;
            let list: ListComputeHostsRes =
                call_json(self.host.as_ref(), dyna_compute_hosts_contracts::COMPUTE_HOSTS, "list", &Value::Null)
                    .await
                    .map_err(|e| CiError::Other(e.message))?;
            let now = self.host.now_secs();
            let out = list
                .hosts
                .into_iter()
                .map(|h| {
                    let cfg = ci_cfg.get(&h.id);
                    let mem_bytes = (h.memory_mb_total as i64) * 1024 * 1024;
                    let mem_used =
                        (h.memory_mb_total.saturating_sub(h.memory_mb_free) as i64) * 1024 * 1024;
                    let disk_bytes = 200 * GIB;
                    HostInfo {
                        name: h.id,
                        state: if h.reachable {
                            HostState::Ready
                        } else {
                            HostState::Unreachable
                        },
                        health: HostHealth::Healthy,
                        ci: cfg.is_some_and(|c| c.ci_enabled),
                        no_agents: !h.agents_enabled,
                        ci_scale: cfg.map_or(1, |c| c.ci_scale.clamp(1, 4)),
                        cpus: (h.cpu_milli_total / 1000).max(1) as i32,
                        mem_bytes,
                        mem_used,
                        cpu_used: None,
                        disk_bytes,
                        disk_floor: disk_floor(disk_bytes),
                        checked_at_secs: now,
                        rooms: Vec::new(),
                        pool: String::new(),
                        assigned_box: String::new(),
                        problem: String::new(),
                        services: Vec::new(),
                    }
                })
                .collect();
            Ok(out)
        })
    }

    fn lifecycle_boxes<'a>(&'a self) -> BoxFuture<'a, Result<Vec<LifecycleBox>, CiError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn pools<'a>(&'a self) -> BoxFuture<'a, Result<Vec<PoolNode>, CiError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn services<'a>(&'a self, _room: &'a str) -> BoxFuture<'a, Result<Vec<ServiceRecord>, CiError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
