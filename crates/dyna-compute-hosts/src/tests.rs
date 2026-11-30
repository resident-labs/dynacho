#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use dyna_compute_hosts_contracts::{
    ComputeHost, HostExecRes, HostReservation, ListComputeHostsRes, ListReservationsRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::ID;
use crate::native::ComputeHostsNativePlugin;

struct FakeHost {
    store: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    emitted: Mutex<Vec<String>>,
    kernel: Mutex<Option<Value>>,
    now: Mutex<u64>,
    inject_conflicts: Mutex<usize>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            store: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            emitted: Mutex::new(Vec::new()),
            kernel: Mutex::new(None),
            now: Mutex::new(1_000),
            inject_conflicts: Mutex::new(0),
        }
    }
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (services::KERNEL_CONTROL, "status") => self.kernel_status(),
            ("service.compute_host.ssh", "exec") => Ok(json!({
                "stdout": "ok\n",
                "stderr": "",
                "exit_code": 0
            })),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let (value, version) = store
            .get(&(request.namespace, request.key))
            .cloned()
            .map_or((None, 0), |(val, ver)| (Some(val), ver));
        Ok(json!({ "value": value, "version": version }))
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let request: KvBatchReq = decode(input)?;
        let mut conflicts_left = self.inject_conflicts.lock().unwrap();
        if *conflicts_left > 0 {
            *conflicts_left -= 1;
            return Ok(serde_json::to_value(KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts: vec![KvConflict {
                    namespace: "compute_hosts".to_owned(),
                    key: "injected".to_owned(),
                    expected_version: 0,
                    actual_version: 1,
                }],
            })
            .expect("serialize"));
        }
        drop(conflicts_left);
        let mut store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(conflict) = find_cas_conflict(&store, &request.ops) {
            return Ok(serde_json::to_value(KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts: vec![conflict],
            })
            .expect("serialize"));
        }
        let versions = apply_cas_ops(&mut store, request.ops);
        Ok(serde_json::to_value(KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
        .expect("serialize"))
    }

    fn kernel_status(&self) -> Result<Value, HostError> {
        self.kernel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| HostError::new("missing", "kernel control is absent"))
    }

    fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((service.to_owned(), method.to_owned(), input.clone()));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn now_secs(&self) -> u64 {
        *self.now.lock().unwrap()
    }
}

fn find_cas_conflict(
    store: &BTreeMap<(String, String), (Value, u64)>,
    ops: &[KvBatchOp],
) -> Option<KvConflict> {
    for op in ops {
        let (ns, key, expected) = match op {
            KvBatchOp::Put {
                namespace,
                key,
                expected_version,
                ..
            }
            | KvBatchOp::Delete {
                namespace,
                key,
                expected_version,
            } => (namespace, key, *expected_version),
        };
        let actual = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
        if let Some(exp) = expected
            && exp != actual
        {
            return Some(KvConflict {
                namespace: ns.clone(),
                key: key.clone(),
                expected_version: exp,
                actual_version: actual,
            });
        }
    }
    None
}

fn apply_cas_ops(
    store: &mut BTreeMap<(String, String), (Value, u64)>,
    ops: Vec<KvBatchOp>,
) -> Vec<u64> {
    let mut versions = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            KvBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } => {
                let next = store
                    .get(&(namespace.clone(), key.clone()))
                    .map_or(1, |(_, v)| v + 1);
                store.insert((namespace, key), (value, next));
                versions.push(next);
            }
            KvBatchOp::Delete { namespace, key, .. } => {
                store.remove(&(namespace, key));
                versions.push(0);
            }
        }
    }
    versions
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, method, input))
}

fn ok(host: &FakeHost, method: &str, input: Value) -> Value {
    call(host, method, input).expect("dispatch")
}

fn make_host(id: &str, cpu_milli: u32, memory_mb: u64, reachable: bool) -> ComputeHost {
    ComputeHost {
        id: id.to_owned(),
        plugin_id: "dyna.compute-host-ssh".to_owned(),
        service: "service.compute_host.ssh".to_owned(),
        label: id.to_owned(),
        cpu_milli_total: cpu_milli,
        cpu_milli_free: cpu_milli,
        memory_mb_total: memory_mb,
        memory_mb_free: memory_mb,
        agents_enabled: true,
        reachable,
    }
}

fn register(host: &FakeHost, entry: ComputeHost) {
    let _ = ok(host, "register", json!({ "host": entry }));
}

#[test]
fn register_unregister_and_list_sorts_local_first() {
    let host = FakeHost::default();
    register(&host, make_host("zeta", 4000, 8192, true));
    register(&host, make_host("alpha", 4000, 8192, true));
    register(&host, make_host("local", 4000, 8192, true));
    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    let ids: Vec<String> = listed.hosts.iter().map(|h| h.id.clone()).collect();
    assert_eq!(ids, vec!["local", "alpha", "zeta"]);
    assert_eq!(
        host.emitted(),
        vec![dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED.to_owned(); 3]
    );

    let _ = ok(&host, "unregister", json!({ "id": "alpha" }));
    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    let ids: Vec<String> = listed.hosts.iter().map(|h| h.id.clone()).collect();
    assert_eq!(ids, vec!["local", "zeta"]);
}

#[test]
fn reserve_subtracts_capacity_and_prevents_overbooking() {
    let host = FakeHost::default();
    register(&host, make_host("local", 4000, 8192, true));
    let first: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({
            "reservation_id": "r1",
            "host_id": "local",
            "cpu_milli": 3000,
            "memory_mb": 4096
        }),
    ))
    .expect("reserve 1");
    assert_eq!(first.host_id, "local");

    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.hosts[0].cpu_milli_free, 1000);
    assert_eq!(listed.hosts[0].memory_mb_free, 4096);

    let err = call(
        &host,
        "reserve",
        json!({
            "reservation_id": "r2",
            "host_id": "local",
            "cpu_milli": 2000,
            "memory_mb": 2048
        }),
    )
    .expect_err("overbook");
    assert_eq!(err.code, "insufficient_capacity");

    let same: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({
            "reservation_id": "r1",
            "host_id": "local",
            "cpu_milli": 3000,
            "memory_mb": 4096
        }),
    ))
    .expect("idempotent");
    assert_eq!(same, first);

    let _ = ok(&host, "release", json!({ "reservation_id": "r1" }));
    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.hosts[0].cpu_milli_free, 4000);
    assert_eq!(listed.hosts[0].memory_mb_free, 8192);
}

#[test]
fn auto_reserve_prefers_local_then_largest_free_memory() {
    let host = FakeHost::default();
    register(&host, make_host("local", 2000, 4096, true));
    register(&host, make_host("small", 4000, 8192, true));
    register(&host, make_host("big", 4000, 32768, true));

    let r1: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r1", "cpu_milli": 2000, "memory_mb": 4096 }),
    ))
    .expect("r1");
    assert_eq!(r1.host_id, "local");

    let r2: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r2", "cpu_milli": 2000, "memory_mb": 4096 }),
    ))
    .expect("r2");
    assert_eq!(r2.host_id, "big");
}

#[test]
fn set_agents_false_blocks_new_reservations_and_survives_refresh() {
    let host = FakeHost::default();
    register(&host, make_host("local", 4000, 8192, true));
    let _ = ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r1", "host_id": "local", "cpu_milli": 1000, "memory_mb": 1024 }),
    );
    let _ = ok(
        &host,
        "set_agents",
        json!({ "host_id": "local", "enabled": false }),
    );
    register(&host, make_host("local", 4000, 8192, true));

    let err = call(
        &host,
        "reserve",
        json!({ "reservation_id": "r2", "host_id": "local", "cpu_milli": 1000, "memory_mb": 1024 }),
    )
    .expect_err("blocked");
    assert_eq!(err.code, "host_unavailable");

    let res_list: ListReservationsRes =
        decode(ok(&host, "list_reservations", Value::Null)).expect("reservations");
    assert_eq!(res_list.reservations.len(), 1);
    assert_eq!(res_list.reservations[0].reservation_id, "r1");
}

#[test]
fn exec_forwards_to_provider_and_rejects_unreachable() {
    let host = FakeHost::default();
    register(&host, make_host("arch", 8000, 16384, true));
    register(&host, make_host("down", 8000, 16384, false));

    let res: HostExecRes = decode(ok(
        &host,
        "exec",
        json!({ "host_id": "arch", "argv": ["uname", "-a"] }),
    ))
    .expect("exec");
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout, "ok\n");
    assert!(host.calls().iter().any(|(svc, method, _)| {
        svc == "service.compute_host.ssh" && method == "exec"
    }));

    let err = call(
        &host,
        "exec",
        json!({ "host_id": "down", "argv": ["uname"] }),
    )
    .expect_err("unreachable");
    assert_eq!(err.code, "host_unavailable");
}

#[test]
fn list_filters_to_active_plugins_when_kernel_control_present() {
    let host = FakeHost {
        kernel: Mutex::new(Some(json!({
            "plugins": [
                { "id": "dyna.compute-host-ssh", "state": "Active" },
                { "id": "dyna.compute-host-other", "state": "Loaded" }
            ]
        }))),
        ..FakeHost::default()
    };
    register(&host, make_host("local", 4000, 8192, true));
    let mut inactive = make_host("other", 4000, 8192, true);
    inactive.plugin_id = "dyna.compute-host-other".to_owned();
    register(&host, inactive);

    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.hosts.len(), 1);
    assert_eq!(listed.hosts[0].id, "local");
}

#[test]
fn cas_conflict_retries_and_exhaustion_errors() {
    let host = FakeHost::default();
    register(&host, make_host("local", 4000, 8192, true));
    *host.inject_conflicts.lock().unwrap() = 2;
    let res: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r-cas", "host_id": "local", "cpu_milli": 1000, "memory_mb": 1024 }),
    ))
    .expect("retried");
    assert_eq!(res.host_id, "local");

    *host.inject_conflicts.lock().unwrap() = 10;
    let err = call(
        &host,
        "reserve",
        json!({ "reservation_id": "r-fail", "host_id": "local", "cpu_milli": 1000, "memory_mb": 1024 }),
    )
    .expect_err("exhausted");
    assert_eq!(err.code, "cas_conflict");
}

#[test]
fn reservation_ttl_expires_and_renew_extends_lease() {
    let host = FakeHost::default();
    register(&host, make_host("local", 2000, 4096, true));
    let first: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({
            "reservation_id": "r-ttl",
            "host_id": "local",
            "cpu_milli": 2000,
            "memory_mb": 4096,
            "ttl_secs": 60
        }),
    ))
    .expect("reserve");
    assert_eq!(first.expires_at, 1_060);

    *host.now.lock().unwrap() = 1_030;
    let renewed: HostReservation = decode(ok(
        &host,
        "renew",
        json!({ "reservation_id": "r-ttl", "ttl_secs": 120 }),
    ))
    .expect("renew");
    assert_eq!(renewed.expires_at, 1_150);

    *host.now.lock().unwrap() = 1_150;
    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.hosts[0].cpu_milli_free, 2000);
    let active: ListReservationsRes =
        decode(ok(&host, "list_reservations", Value::Null)).expect("res");
    assert!(active.reservations.is_empty());

    let renew_expired = call(&host, "renew", json!({ "reservation_id": "r-ttl" }))
        .expect_err("expired");
    assert_eq!(renew_expired.code, "reservation_not_found");

    let second: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({
            "reservation_id": "r-next",
            "host_id": "local",
            "cpu_milli": 2000,
            "memory_mb": 4096
        }),
    ))
    .expect("reclaim expired capacity");
    assert_eq!(second.expires_at, 1_450);
}

#[test]
fn reserve_workload_any_allows_agents_disabled_host_with_checks() {
    let host = FakeHost::default();
    let mut runner = make_host("ci-box", 4000, 8192, true);
    runner.agents_enabled = false;
    register(&host, runner);
    let mut down = make_host("down-box", 4000, 8192, false);
    down.agents_enabled = false;
    register(&host, down);

    for req in [
        json!({ "reservation_id": "r-def", "host_id": "ci-box", "cpu_milli": 2000, "memory_mb": 4096 }),
        json!({ "reservation_id": "r-ag", "host_id": "ci-box", "cpu_milli": 2000, "memory_mb": 4096, "workload": "agents" }),
        json!({ "reservation_id": "r-auto", "cpu_milli": 2000, "memory_mb": 4096 }),
    ] {
        assert!(call(&host, "reserve", req).is_err());
    }

    let ok_res: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r-ci-1", "host_id": "ci-box", "cpu_milli": 3000, "memory_mb": 4096, "workload": "any" }),
    ))
    .expect("any workload succeeds");
    assert_eq!(ok_res.host_id, "ci-box");

    let overbook = call(
        &host,
        "reserve",
        json!({ "reservation_id": "r-ci-2", "host_id": "ci-box", "cpu_milli": 2000, "memory_mb": 2048, "workload": "any" }),
    )
    .expect_err("capacity enforced");
    assert_eq!(overbook.code, "insufficient_capacity");

    let unreachable = call(
        &host,
        "reserve",
        json!({ "reservation_id": "r-down", "host_id": "down-box", "cpu_milli": 1000, "memory_mb": 1024, "workload": "any" }),
    )
    .expect_err("reachability enforced");
    assert_eq!(unreachable.code, "host_unavailable");
}

#[test]
fn native_manifest_matches_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = ComputeHostsNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(
        manifest.provides,
        vec![dyna_compute_hosts_contracts::COMPUTE_HOSTS.to_owned()]
    );
    assert_eq!(manifest.requires, vec![services::STORAGE.to_owned()]);
}

fn policy_error(caller: Option<&str>, method: &str) -> String {
    use nacho_kernel::PluginInstance;
    let plugin = ComputeHostsNativePlugin::new();
    block_on(plugin.invoke_service_from(
        caller,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        method,
        nacho_kernel::Payload::empty(),
    ))
    .map(|_| ())
    .unwrap_err()
    .to_string()
}

fn assert_denied(caller: Option<&str>, method: &str) {
    let err = policy_error(caller, method);
    assert!(
        err.contains("not permitted") || err.contains("caller identity"),
        "{caller:?} {method}: {err}"
    );
}

fn assert_allowed(caller: &str, method: &str) {
    let err = policy_error(Some(caller), method);
    assert!(err.contains("not mounted"), "{caller} {method}: {err}");
}

#[test]
fn caller_policy_denies_unlisted_callers_and_fails_closed() {
    for method in [
        "reserve",
        "renew",
        "release",
        "exec",
        "register",
        "unregister",
        "set_agents",
    ] {
        assert_denied(None, method);
        assert_denied(Some("evil.plugin"), method);
    }
    assert_denied(None, "list");
    assert_denied(Some("evil.plugin"), "nonexistent");
    assert_denied(Some("dyna.owner"), "reserve");
    assert_denied(Some("dyna.runtime-podman"), "register");
    assert_denied(Some("dyna.compute-host-ssh"), "reserve");
    for caller in ["dyna.images", "dyna.sharedfs"] {
        for method in ["reserve", "renew", "release"] {
            assert_denied(Some(caller), method);
        }
    }
}

#[test]
fn caller_policy_allows_the_listed_callers() {
    for caller in [
        "dyna.runtime-podman",
        "dyna.images",
        "dyna.ci",
        "dyna.sharedfs",
    ] {
        assert_allowed(caller, "exec");
    }
    for caller in ["dyna.runtime-podman", "dyna.ci"] {
        for method in ["reserve", "renew", "release"] {
            assert_allowed(caller, method);
        }
    }
    for method in ["register", "unregister"] {
        assert_allowed("dyna.compute-host-ssh", method);
    }
    assert_allowed("dyna.owner", "set_agents");
    assert_allowed("evil.plugin", "list");
    assert_allowed("evil.plugin", "list_reservations");
}
