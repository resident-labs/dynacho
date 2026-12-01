use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};

use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, HostExecReq, HostExecRes};
#[cfg(feature = "native")]
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "native")]
use serde_json::json;

use crate::api::{self, BoxRecord};
use crate::host::{Host, HostError, call_json, encode};
use crate::launch::BoxState;
#[cfg(feature = "native")]
use crate::manifest::ID;

const STATS_TTL_MS: u64 = 10_000;
const DISK_TTL_MS: u64 = 300_000;
const EXEC_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoxStatsReq {
    pub session_id: String,
    #[serde(default)]
    pub cached_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct BoxStatsRes {
    pub session_id: String,
    pub reading: Option<BoxReading>,
    #[serde(default)]
    pub pending: bool,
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
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

pub(crate) async fn box_stats<H: Host>(host: &H, request: BoxStatsReq) -> Result<Value, HostError> {
    let record = api::load_box(host, &request.session_id).await?;
    let Some(record) = record.filter(|record| record.state == BoxState::Ready) else {
        return encode(&BoxStatsRes {
            session_id: request.session_id,
            reading: None,
            pending: false,
        });
    };
    let key = format!("{}/{}", record.host_id, record.container_name);
    let now = host.now_ms();
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if request.cached_only
        && let Some(response) = cached_only_response(host, &record, &key, now, cached.as_ref())
    {
        return response;
    }
    let entry = match cached {
        Some(entry) if now.saturating_sub(entry.read_at_ms) < STATS_TTL_MS => entry,
        previous => {
            let cpu_limit = f64::from(api::load_config(host).await?.cpu_milli) / 1000.0;
            let entry = measure(host, &record, now, cpu_limit, previous).await;
            store_cache(key, entry.clone(), now);
            entry
        }
    };
    encode(&BoxStatsRes {
        session_id: request.session_id,
        reading: Some(entry.outcome?),
        pending: false,
    })
}

fn cached_only_response<H: Host>(
    host: &H,
    record: &BoxRecord,
    key: &str,
    now: u64,
    cached: Option<&Entry>,
) -> Option<Result<Value, HostError>> {
    let session_id = record.session_id.clone();
    if let Some(entry) = cached
        && now.saturating_sub(entry.read_at_ms) < STATS_TTL_MS
    {
        return Some(match entry.outcome.clone() {
            Ok(reading) => encode(&BoxStatsRes {
                session_id,
                reading: Some(reading),
                pending: false,
            }),
            Err(error) => Err(error),
        });
    }
    if !trigger_refresh(host, record.clone(), key.to_owned()) {
        return None;
    }
    let reading = cached.and_then(|entry| entry.outcome.clone().ok());
    Some(encode(&BoxStatsRes {
        session_id,
        reading,
        pending: true,
    }))
}

fn trigger_refresh<H: Host>(host: &H, record: BoxRecord, key: String) -> bool {
    {
        let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if !in_flight.insert(key.clone()) {
            return true;
        }
    }
    if !host.spawn_box_stats(record, key.clone()) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        return false;
    }
    true
}

fn store_cache(key: String, entry: Entry, now: u64) {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|_, kept| now.saturating_sub(kept.read_at_ms) < DISK_TTL_MS);
    cache.insert(key, entry);
}

#[cfg(feature = "native")]
struct InFlightGuard(String);

#[cfg(feature = "native")]
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

#[cfg(feature = "native")]
pub(crate) async fn refresh_background<H: Host>(host: &H, record: &BoxRecord, key: String) {
    let _guard = InFlightGuard(key.clone());
    let now = host.now_ms();
    let previous = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    let cpu_limit = match api::load_config(host).await {
        Ok(config) => f64::from(config.cpu_milli) / 1000.0,
        Err(_) => return,
    };
    let entry = measure(host, record, now, cpu_limit, previous).await;
    store_cache(key, entry, now);
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "box_stats_updated", "plugin_id": ID }),
        )
        .await;
}

async fn measure<H: Host>(
    host: &H,
    record: &BoxRecord,
    now: u64,
    cpu_limit: f64,
    previous: Option<Entry>,
) -> Entry {
    let cpu = previous.as_ref().and_then(|entry| entry.cpu);
    let prev_disk = previous.and_then(|entry| entry.disk);
    let fresh_disk = prev_disk.filter(|sample| now.saturating_sub(sample.at_ms) < DISK_TTL_MS);
    let (stats_res, disk_opt) = if fresh_disk.is_some() {
        (read_stats(host, record).await, None)
    } else {
        join2(read_stats(host, record), read_disk(host, record)).await
    };
    let stats = match stats_res {
        Ok(stats) => stats,
        Err(error) => {
            return Entry {
                read_at_ms: now,
                outcome: Err(error),
                cpu,
                disk: prev_disk,
            };
        }
    };
    let cpu_used = match cpu {
        Some(last) if stats.cpu_nano >= last.cpu_nano && stats.system_nano > last.system_nano => {
            (stats.cpu_nano - last.cpu_nano) as f64 / (stats.system_nano - last.system_nano) as f64
        }
        _ => stats.avg_cpu / 100.0,
    };
    let disk = fresh_disk.unwrap_or_else(|| DiskSample {
        at_ms: now,
        bytes: disk_opt.or_else(|| prev_disk.and_then(|sample| sample.bytes)),
    });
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

struct Join2<A: Future, B: Future> {
    a: Option<Pin<Box<A>>>,
    b: Option<Pin<Box<B>>>,
    out_a: Option<A::Output>,
    out_b: Option<B::Output>,
}

impl<A: Future, B: Future> Unpin for Join2<A, B> {}

impl<A: Future, B: Future> Future for Join2<A, B> {
    type Output = (A::Output, B::Output);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(fut) = self.a.as_mut()
            && let Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_a = Some(val);
            self.a = None;
        }
        if let Some(fut) = self.b.as_mut()
            && let Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_b = Some(val);
            self.b = None;
        }
        if self.out_a.is_some()
            && self.out_b.is_some()
            && let (Some(a), Some(b)) = (self.out_a.take(), self.out_b.take())
        {
            return Poll::Ready((a, b));
        }
        Poll::Pending
    }
}

async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    Join2 {
        a: Some(Box::pin(a)),
        b: Some(Box::pin(b)),
        out_a: None,
        out_b: None,
    }
    .await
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
