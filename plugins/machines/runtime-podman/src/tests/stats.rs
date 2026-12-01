use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use dyna_compute_hosts_contracts::{COMPUTE_HOSTS, HostExecReq, HostExecRes};
use nacho_contracts::topics;
use serde_json::{Value, json};

use super::{FakeHost, block_on, call, decode, turn_input};
use crate::host::{Host, HostError, HostFuture};
use crate::stats::{BoxReading, BoxStatsReq, BoxStatsRes};

const GIB: u64 = 1024 * 1024 * 1024;

fn stats_line(cpu_nano: u64, system_nano: u64) -> String {
    json!({
        "AvgCPU": 25.0,
        "ContainerID": "cid123",
        "Name": "box",
        "CPU": 0.0,
        "CPUNano": cpu_nano,
        "CPUSystemNano": 0,
        "SystemNano": system_nano,
        "MemUsage": 86_000_000,
        "MemLimit": 2 * GIB,
        "MemPerc": 4.0,
        "Network": {},
        "BlockInput": 0,
        "BlockOutput": 0,
        "PIDs": 7,
        "UpTime": cpu_nano,
        "Duration": cpu_nano
    })
    .to_string()
        + "\n"
}

fn awake_box(session_id: &str) -> FakeHost {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input(session_id, None)).expect("wake");
    *host.clock_ms.lock().unwrap() = Some(1_000_000);
    *host.stats_output.lock().unwrap() = stats_line(4_000_000_000, 100_000_000_000);
    *host.du_output.lock().unwrap() = "4100000\t/box\n".to_owned();
    host
}

fn read(host: &FakeHost, session_id: &str) -> BoxReading {
    let res: BoxStatsRes =
        decode(call(host, "box_stats", json!({ "session_id": session_id })).expect("stats"))
            .unwrap();
    assert_eq!(res.session_id, session_id);
    res.reading.expect("a reading")
}

fn execs_of(host: &FakeHost, verb: &str) -> usize {
    host.exec_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.argv.get(1).map(String::as_str) == Some(verb))
        .count()
}

#[test]
fn box_stats_reads_cpu_memory_and_disk_from_podman() {
    let host = awake_box("s-stats-read");
    let reading = read(&host, "s-stats-read");
    assert_eq!(
        reading,
        BoxReading {
            cpu_used: 0.25,
            cpu_limit: 2.0,
            mem_used_bytes: 86_000_000,
            mem_limit_bytes: 2 * GIB,
            disk_used_bytes: Some(4_100_000 * 1024),
            measured_at_ms: 1_000_000,
        }
    );
    let execs = host.exec_calls.lock().unwrap();
    let stats = execs
        .iter()
        .find(|req| req.argv.get(1).map(String::as_str) == Some("stats"))
        .expect("stats exec");
    assert_eq!(stats.host_id, "local");
    assert_eq!(stats.timeout_ms, Some(5_000));
    assert!(stats.argv.contains(&"--no-stream".to_owned()));
}

#[test]
fn box_stats_is_cached_for_ten_seconds_then_measures_cpu_since_the_last_read() {
    let host = awake_box("s-stats-cache");
    let first = read(&host, "s-stats-cache");
    *host.stats_output.lock().unwrap() = stats_line(9_000_000_000, 110_000_000_000);
    *host.clock_ms.lock().unwrap() = Some(1_009_999);
    assert_eq!(read(&host, "s-stats-cache"), first);
    assert_eq!(execs_of(&host, "stats"), 1);

    *host.clock_ms.lock().unwrap() = Some(1_010_000);
    let second = read(&host, "s-stats-cache");
    assert_eq!(execs_of(&host, "stats"), 2);
    assert!((second.cpu_used - 0.5).abs() < 1e-9);
    assert_eq!(second.measured_at_ms, 1_010_000);
    assert_eq!(second.disk_used_bytes, first.disk_used_bytes);
    assert_eq!(execs_of(&host, "exec"), 1);
}

#[test]
fn box_stats_without_a_box_answers_no_reading() {
    let host = FakeHost::default();
    let res: BoxStatsRes =
        decode(call(&host, "box_stats", json!({ "session_id": "s-stats-none" })).expect("stats"))
            .unwrap();
    assert_eq!(
        res,
        BoxStatsRes {
            session_id: "s-stats-none".to_owned(),
            reading: None,
            pending: false,
        }
    );
    assert!(host.exec_calls.lock().unwrap().is_empty());
}

#[test]
fn box_stats_reports_an_unreachable_host_as_an_error_and_holds_it_for_the_window() {
    let host = awake_box("s-stats-down");
    *host.host_unavailable.lock().unwrap() = true;
    let err = call(&host, "box_stats", json!({ "session_id": "s-stats-down" }))
        .expect_err("host unreachable");
    assert_eq!(err.code, "host_unavailable");
    let again = call(&host, "box_stats", json!({ "session_id": "s-stats-down" }))
        .expect_err("still unreachable");
    assert_eq!(again.code, "host_unavailable");
    assert_eq!(execs_of(&host, "stats"), 1);
}

#[test]
fn box_stats_reports_unreadable_podman_output_as_an_error() {
    let host = awake_box("s-stats-garbled");
    *host.stats_output.lock().unwrap() = String::new();
    let err = call(
        &host,
        "box_stats",
        json!({ "session_id": "s-stats-garbled" }),
    )
    .expect_err("unreadable");
    assert_eq!(err.code, "box_stats_failed");
}

#[test]
fn box_stats_counts_cpu_in_cores_over_wall_time() {
    let host = awake_box("s-stats-cores");
    read(&host, "s-stats-cores");
    *host.stats_output.lock().unwrap() = stats_line(19_000_000_000, 110_000_000_000);
    *host.clock_ms.lock().unwrap() = Some(1_010_000);
    let reading = read(&host, "s-stats-cores");
    assert!((reading.cpu_used - 1.5).abs() < 1e-9);
    assert!(reading.cpu_used <= reading.cpu_limit);
}

#[test]
fn box_stats_cached_only_returns_pending_then_serves_fresh_and_stale() {
    let host = awake_box("s-stats-cached-only");
    let req = json!({ "session_id": "s-stats-cached-only", "cached_only": true });
    let first: BoxStatsRes = decode(call(&host, "box_stats", req.clone()).expect("stats")).unwrap();
    assert_eq!(first.reading, None);
    assert!(first.pending);
    assert_eq!(execs_of(&host, "stats"), 0);
    assert_eq!(host.spawned_stats.lock().unwrap().len(), 1);

    let dedup: BoxStatsRes = decode(call(&host, "box_stats", req.clone()).expect("stats")).unwrap();
    assert!(dedup.pending);
    assert_eq!(host.spawned_stats.lock().unwrap().len(), 1);

    let (record, key) = host.spawned_stats.lock().unwrap()[0].clone();
    block_on(crate::stats::refresh_background(&host, &record, key));
    assert!(
        host.emitted_topics
            .lock()
            .unwrap()
            .iter()
            .any(|t| t == topics::UI_UPDATED)
    );

    let fresh: BoxStatsRes = decode(call(&host, "box_stats", req.clone()).expect("stats")).unwrap();
    assert!(!fresh.pending);
    let reading = fresh.reading.expect("cached reading");
    assert_eq!(reading.disk_used_bytes, Some(4_100_000 * 1024));
    assert_eq!(host.spawned_stats.lock().unwrap().len(), 1);

    *host.clock_ms.lock().unwrap() = Some(1_010_000);
    let stale: BoxStatsRes = decode(call(&host, "box_stats", req).expect("stats")).unwrap();
    assert!(stale.pending);
    assert_eq!(stale.reading, Some(reading));
    assert_eq!(host.spawned_stats.lock().unwrap().len(), 2);
}

struct WaitForDisk<'a> {
    disk_started: &'a AtomicBool,
    polls: usize,
    output: String,
}

impl Future for WaitForDisk<'_> {
    type Output = Result<Value, HostError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.polls += 1;
        assert!(
            self.polls <= 10,
            "read_stats and read_disk did not run concurrently"
        );
        if !self.disk_started.load(Ordering::SeqCst) {
            return Poll::Pending;
        }
        let res = HostExecRes {
            stdout: self.output.clone(),
            stderr: String::new(),
            exit_code: 0,
        };
        Poll::Ready(Ok(serde_json::to_value(res).expect("serialize")))
    }
}

struct ConcurrentStatsHost {
    inner: FakeHost,
    disk_started: AtomicBool,
}

impl Host for ConcurrentStatsHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == COMPUTE_HOSTS && method == "exec" {
            let req: HostExecReq = decode(input.clone()).expect("exec req");
            if req.argv.get(1).map(String::as_str) == Some("stats") {
                return Box::pin(WaitForDisk {
                    disk_started: &self.disk_started,
                    polls: 0,
                    output: self.inner.stats_output.lock().unwrap().clone(),
                });
            }
            if req.argv.iter().any(|arg| arg == "du") {
                self.disk_started.store(true, Ordering::SeqCst);
            }
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }
}

#[test]
fn box_stats_runs_podman_stats_and_du_concurrently() {
    let host = ConcurrentStatsHost {
        inner: awake_box("s-stats-concurrent"),
        disk_started: AtomicBool::new(false),
    };
    let req = BoxStatsReq {
        session_id: "s-stats-concurrent".to_owned(),
        cached_only: false,
    };
    let res: BoxStatsRes =
        decode(block_on(crate::stats::box_stats(&host, req)).expect("stats")).unwrap();
    assert!(host.disk_started.load(Ordering::SeqCst));
    assert!(!res.pending);
    let reading = res.reading.expect("reading");
    assert_eq!(reading.disk_used_bytes, Some(4_100_000 * 1024));
}
