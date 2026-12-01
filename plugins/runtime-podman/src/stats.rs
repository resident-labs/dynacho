use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, HostExecReq, HostExecRes};
use nacho_contracts::runtime::ComputeSessionReq;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{self, BoxRecord};
use crate::host::{Host, HostError, call_json, encode};
use crate::launch::BoxState;

const STATS_TTL_MS: u64 = 10_000;
const DISK_TTL_MS: u64 = 300_000;
const EXEC_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoxStatsRes {
    pub session_id: String,
    pub reading: Option<BoxReading>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoxReading {
    pub cpu_used: f64,
    pub cpu_limit: f64,
    pub mem_used_bytes: u64,
    pub mem_limit_bytes: u64,
    pub disk_used_bytes: Option<u64>,
    pub measured_at_ms: u64,
}

#[derive(Deserialize)]
struct PodmanStats {
    #[serde(rename = "AvgCPU")]
    avg_cpu: f64,
    #[serde(rename = "CPUNano")]
    cpu_nano: u64,
    #[serde(rename = "SystemNano")]
    system_nano: u64,
    #[serde(rename = "MemUsage")]
    mem_usage: u64,
    #[serde(rename = "MemLimit")]
    mem_limit: u64,
}

#[derive(Clone, Copy)]
struct CpuSample {
    cpu_nano: u64,
    system_nano: u64,
}

#[derive(Clone, Copy)]
struct DiskSample {
    at_ms: u64,
    bytes: Option<u64>,
}

#[derive(Clone)]
struct Entry {
    read_at_ms: u64,
    outcome: Result<BoxReading, HostError>,
    cpu: Option<CpuSample>,
    disk: Option<DiskSample>,
}

static CACHE: Mutex<BTreeMap<String, Entry>> = Mutex::new(BTreeMap::new());

pub(crate) async fn box_stats<H: Host>(
    host: &H,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    let record = api::load_box(host, &request.session_id).await?;
    let Some(record) = record.filter(|record| record.state == BoxState::Ready) else {
        return encode(&BoxStatsRes {
            session_id: request.session_id,
            reading: None,
        });
    };
    let key = format!("{}/{}", record.host_id, record.container_name);
    let now = host.now_ms();
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    let entry = match cached {
        Some(entry) if now.saturating_sub(entry.read_at_ms) < STATS_TTL_MS => entry,
        previous => {
            let cpu_limit = f64::from(api::load_config(host).await?.cpu_milli) / 1000.0;
            let entry = measure(host, &record, now, cpu_limit, previous).await;
            let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
            cache.retain(|_, kept| now.saturating_sub(kept.read_at_ms) < DISK_TTL_MS);
            cache.insert(key, entry.clone());
            entry
        }
    };
    encode(&BoxStatsRes {
        session_id: request.session_id,
        reading: Some(entry.outcome?),
    })
}

async fn measure<H: Host>(
    host: &H,
    record: &BoxRecord,
    now: u64,
    cpu_limit: f64,
    previous: Option<Entry>,
) -> Entry {
    let cpu = previous.as_ref().and_then(|entry| entry.cpu);
    let disk = previous.and_then(|entry| entry.disk);
    let stats = match read_stats(host, record).await {
        Ok(stats) => stats,
        Err(error) => {
            return Entry {
                read_at_ms: now,
                outcome: Err(error),
                cpu,
                disk,
            };
        }
    };
    let cpu_used = match cpu {
        Some(last) if stats.cpu_nano >= last.cpu_nano && stats.system_nano > last.system_nano => {
            (stats.cpu_nano - last.cpu_nano) as f64 / (stats.system_nano - last.system_nano) as f64
        }
        _ => stats.avg_cpu / 100.0,
    };
    let disk = match disk {
        Some(sample) if now.saturating_sub(sample.at_ms) < DISK_TTL_MS => sample,
        last => DiskSample {
            at_ms: now,
            bytes: read_disk(host, record)
                .await
                .or(last.and_then(|sample| sample.bytes)),
        },
    };
    Entry {
        read_at_ms: now,
        outcome: Ok(BoxReading {
            cpu_used,
            cpu_limit,
            mem_used_bytes: stats.mem_usage,
            mem_limit_bytes: stats.mem_limit,
            disk_used_bytes: disk.bytes,
            measured_at_ms: now,
        }),
        cpu: Some(CpuSample {
            cpu_nano: stats.cpu_nano,
            system_nano: stats.system_nano,
        }),
        disk: Some(disk),
    }
}

async fn read_stats<H: Host>(host: &H, record: &BoxRecord) -> Result<PodmanStats, HostError> {
    let argv = [
        "podman",
        "stats",
        "--no-stream",
        "--no-reset",
        "--format",
        "{{json .ContainerStats}}",
        record.container_name.as_str(),
    ];
    let res = exec(host, &record.host_id, &argv).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "box_stats_failed",
            format!(
                "podman stats {} failed: {}",
                record.container_name,
                res.stderr.trim()
            ),
        ));
    }
    serde_json::from_str(res.stdout.trim()).map_err(|error| {
        HostError::new(
            "box_stats_failed",
            format!("unreadable podman stats output: {error}"),
        )
    })
}

async fn read_disk<H: Host>(host: &H, record: &BoxRecord) -> Option<u64> {
    let argv = [
        "podman",
        "exec",
        record.container_name.as_str(),
        "timeout",
        "4",
        "nice",
        "-n",
        "19",
        "du",
        "-skx",
        "/box",
    ];
    let res = exec(host, &record.host_id, &argv).await.ok()?;
    let kib: u64 = res.stdout.split_whitespace().next()?.parse().ok()?;
    Some(kib.saturating_mul(1024))
}

async fn exec<H: Host>(host: &H, host_id: &str, argv: &[&str]) -> Result<HostExecRes, HostError> {
    let req = HostExecReq {
        host_id: host_id.to_owned(),
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        stdin: None,
        timeout_ms: Some(EXEC_TIMEOUT_MS),
        stream_session_id: None,
    };
    call_json(host, COMPUTE_HOSTS, "exec", &req).await
}
