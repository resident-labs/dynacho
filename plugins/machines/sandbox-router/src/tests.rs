#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::runtime::{
    ComputeState, ComputeStatus, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE,
    METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, RuntimeReadiness, RuntimeTarget,
    SandboxCapacityRes, SandboxEnsureRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, SessionLocks, decode};
use crate::manifest::{ERR_NEEDS_VM, ERR_SANDBOX_UNAVAILABLE, NAMESPACE, POLICY_KEY, SERVICE, TOPIC_TICK};
use crate::policy::{MonthlyUsage, PinRecord, pin_key, year_month_utc};

mod clear;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    runtimes: Mutex<Vec<RuntimeTarget>>,
    capacities: Mutex<BTreeMap<String, SandboxCapacityRes>>,
    ensure_failures: Mutex<BTreeMap<String, String>>,
    clear_failure: Mutex<Option<HostError>>,
    invoke_failures: Mutex<BTreeMap<(String, String), String>>,
    compute_states: Mutex<BTreeMap<String, ComputeState>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    now_ms: Mutex<u64>,
}

impl FakeHost {
    fn add_runtime(&self, id: &str, service: &str, readiness: RuntimeReadiness) {
        self.add_runtime_with_priority(id, service, readiness, 50);
    }

    fn add_runtime_with_priority(
        &self,
        id: &str,
        service: &str,
        readiness: RuntimeReadiness,
        priority: i32,
    ) {
        self.add_non_sandbox_runtime_with_priority(id, service, readiness, priority);
        self.set_capacity(service, None, true);
    }

    fn add_non_sandbox_runtime_with_priority(
        &self,
        id: &str,
        service: &str,
        readiness: RuntimeReadiness,
        priority: i32,
    ) {
        self.runtimes.lock().unwrap().push(RuntimeTarget {
            id: id.to_owned(),
            plugin_id: format!("test.{id}"),
            service: service.to_owned(),
            label: id.to_owned(),
            icon: "box".to_owned(),
            description: String::new(),
            priority,
            readiness,
            status_detail: None,
            connect_action: None,
            connect_label: None,
            disconnect_action: None,
            deploy_plan: None,
            auth_prompt: None,
            inventory: None,
        });
    }

    fn set_capacity(&self, service: &str, available_slots: Option<u32>, healthy: bool) {
        self.capacities.lock().unwrap().insert(
            service.to_owned(),
            SandboxCapacityRes {
                available_slots,
                active_sessions: 0,
                healthy,
            },
        );
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let ns = input.get("namespace").and_then(Value::as_str).unwrap_or("");
        let prefix = input.get("prefix").and_then(Value::as_str).unwrap_or("");
        let entries: Vec<Value> = self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
            .map(|((_, k), v)| json!({ "key": k, "value": v }))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn handle_backend(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            METHOD_SANDBOX_CAPACITY => self
                .capacities
                .lock()
                .unwrap()
                .get(service)
                .cloned()
                .map(|c| serde_json::to_value(c).unwrap())
                .ok_or_else(|| HostError::new("unknown_method", "no capacity")),
            METHOD_SANDBOX_ENSURE => self.handle_ensure(service, &input),
            METHOD_SANDBOX_LIST_TOOLS => Ok(json!({ "tools": [{ "name": "run_command" }] })),
            METHOD_SANDBOX_INVOKE_TOOL => self.handle_invoke(service, &input),
            "compute_status" => {
                let sid = input["session_id"].as_str().unwrap_or("").to_owned();
                let state = self
                    .compute_states
                    .lock()
                    .unwrap()
                    .get(&sid)
                    .copied()
                    .unwrap_or(ComputeState::Awake);
                Ok(serde_json::to_value(ComputeStatus {
                    session_id: sid,
                    runtime_id: service.to_owned(),
                    state,
                    ..ComputeStatus::default()
                })
                .unwrap())
            }
            "sleep_compute" => Ok(json!({ "ok": true })),
            "clear" => match self.clear_failure.lock().unwrap().clone() {
                Some(err) => Err(err),
                None => Ok(json!({ "session_id": input["session_id"], "cleared": true })),
            },
            _ => Err(HostError::new("unknown_method", format!("{service}.{method}"))),
        }
    }

    fn handle_ensure(&self, service: &str, input: &Value) -> Result<Value, HostError> {
        if let Some(code) = self.ensure_failures.lock().unwrap().get(service) {
            return Err(HostError::new(code.clone(), "capacity exhausted"));
        }
        let sid = input["session_id"].as_str().unwrap_or("").to_owned();
        let runtime_id = self
            .runtimes
            .lock()
            .unwrap()
            .iter()
            .find(|rt| rt.service == service)
            .map(|rt| rt.id.clone())
            .unwrap_or_else(|| service.to_owned());
        Ok(serde_json::to_value(SandboxEnsureRes {
            session_id: sid,
            runtime_id,
            ready: true,
            instance_id: Some("box-1".to_owned()),
            detail: None,
        })
        .unwrap())
    }

    fn handle_invoke(&self, service: &str, input: &Value) -> Result<Value, HostError> {
        let tool = input["tool_name"].as_str().unwrap_or("").to_owned();
        if let Some(code) = self
            .invoke_failures
            .lock()
            .unwrap()
            .get(&(service.to_owned(), tool))
        {
            return Err(HostError::new(code.clone(), "requires vm"));
        }
        Ok(json!({ "ok": true, "summary": service, "output": "ok" }))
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
            .unwrap()
            .push((service.to_owned(), method.to_owned(), input.clone()));
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = decode(input).unwrap();
                let val = self.store.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Ok(json!({ "value": val }))
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = decode(input).unwrap();
                self.store.lock().unwrap().insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = decode(input).unwrap();
                self.store.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::RUNTIMES, "list") => Ok(json!({
                "runtimes": self.runtimes.lock().unwrap().clone(),
                "default_runtime_id": "local",
            })),
            (services::RUNTIMES, "register" | "unregister")
            | (services::TIMER, "schedule" | "cancel") => Ok(Value::Null),
            (services::TOOLS, _) => {
                panic!("sandbox-router must never call service.tools ({method}): {input}");
            }
            _ => self.handle_backend(service, method, input),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn now_ms(&self) -> u64 {
        *self.now_ms.lock().unwrap()
    }
}

fn run<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    let locks = SessionLocks::default();
    run(api::dispatch(host, &locks, SERVICE, method, input))
}

fn configure_three_tiers(host: &FakeHost) {
    call(
        host,
        "configure",
        json!({
            "tiers": [
                {
                    "runtime_id": "podman",
                    "priority": 10,
                    "enabled": true,
                    "monthly_budget": { "kind": "unlimited" }
                },
                {
                    "runtime_id": "cloudflare",
                    "priority": 20,
                    "enabled": true,
                    "max_concurrent": 2,
                    "monthly_budget": { "kind": "gib_hours", "limit_gib_hours": 1, "memory_gib": 1, "hard_cap": true }
                },
                {
                    "runtime_id": "boat",
                    "priority": 30,
                    "enabled": true,
                    "max_concurrent": 5,
                    "monthly_budget": { "kind": "usd_cents", "limit_cents": 2000, "rate_cents_per_hour": 30, "hard_cap": true }
                }
            ]
        }),
    )
    .expect("configure");
}

#[test]
fn routes_by_priority_spills_on_capacity_and_pins_sessions() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    host.add_runtime("cloudflare", "service.runtime.cloudflare", RuntimeReadiness::Ready);
    host.add_runtime("boat", "service.runtime.boat", RuntimeReadiness::Ready);
    host.set_capacity("service.runtime.podman", Some(1), true);
    configure_three_tiers(&host);

    let first: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s1" })).unwrap()).unwrap();
    assert_eq!(first.runtime_id, "podman");

    host.set_capacity("service.runtime.podman", Some(0), true);
    let second: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s2" })).unwrap()).unwrap();
    assert_eq!(second.runtime_id, "cloudflare");

    host.set_capacity("service.runtime.podman", Some(4), true);
    let still_cf: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s2" })).unwrap()).unwrap();
    assert_eq!(still_cf.runtime_id, "cloudflare");

    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(pins.len(), 2);
}

#[test]
fn spills_over_monthly_budget_and_accrues_short_burst_on_sleep() {
    let host = FakeHost::default();
    let base_ms = 1_764_633_600_000u64;
    *host.now_ms.lock().unwrap() = base_ms;
    host.add_runtime("cloudflare", "service.runtime.cloudflare", RuntimeReadiness::Ready);
    host.add_runtime("boat", "service.runtime.boat", RuntimeReadiness::Ready);
    configure_three_tiers(&host);

    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-burst" })).unwrap();
    *host.now_ms.lock().unwrap() = base_ms + 15_000;
    let _ = call(&host, "sleep_compute", json!({ "session_id": "s-burst" })).unwrap();

    let usage: BTreeMap<String, MonthlyUsage> =
        decode(call(&host, "get_usage", Value::Null).unwrap()).unwrap();
    let cf_key = format!("{}:cloudflare", year_month_utc(base_ms));
    assert_eq!(usage[&cf_key].active_secs, 15);
    assert_eq!(usage[&cf_key].gib_secs, 15);

    *host.now_ms.lock().unwrap() = base_ms + 20_000;
    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-burst" })).unwrap();
    *host.now_ms.lock().unwrap() = base_ms + 20_000 + 3_600_000;
    let locks = SessionLocks::default();
    run(api::on_event(&host, &locks, TOPIC_TICK));

    let next: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-new" })).unwrap())
            .unwrap();
    assert_eq!(next.runtime_id, "boat");
}

#[test]
fn unavailable_pinned_backend_errors_until_unpinned() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    host.add_runtime("boat", "service.runtime.boat", RuntimeReadiness::Ready);
    configure_three_tiers(&host);

    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-pin" })).unwrap();
    host.runtimes
        .lock()
        .unwrap()
        .retain(|rt| rt.id != "podman");

    let err = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-pin" })).unwrap_err();
    assert_eq!(err.code, "pinned_backend_unavailable");

    let _ = call(&host, "unpin_session", json!({ "session_id": "s-pin" })).unwrap();
    let moved: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-pin" })).unwrap())
            .unwrap();
    assert_eq!(moved.runtime_id, "boat");
}

fn assert_no_host_fallback_calls(host: &FakeHost) {
    let calls = host.calls.lock().unwrap();
    for (service, method, input) in calls.iter() {
        assert_ne!(
            service,
            services::TOOLS,
            "unexpected host tools call {service}.{method}: {input}"
        );
        assert_ne!(
            input.get("host_only"),
            Some(&Value::Bool(true)),
            "unexpected host_only=true call {service}.{method}: {input}"
        );
    }
}

#[test]
fn legacy_fallback_local_policy_deserializes_and_fails_closed() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.store.lock().unwrap().insert(
        (NAMESPACE.to_owned(), POLICY_KEY.to_owned()),
        json!({
            "tiers": [{ "runtime_id": "podman", "priority": 10, "enabled": true }],
            "fallback_local": true,
            "isolate_first": true
        }),
    );

    let policy_val = call(&host, "get_policy", Value::Null).unwrap();
    assert!(policy_val.get("fallback_local").is_none());
    let cap: SandboxCapacityRes =
        decode(call(&host, METHOD_SANDBOX_CAPACITY, Value::Null).unwrap()).unwrap();
    assert!(!cap.healthy);

    let ensure_err =
        call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-loc" })).unwrap_err();
    assert_eq!(ensure_err.code, ERR_SANDBOX_UNAVAILABLE);

    let list_err =
        call(&host, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "s-loc" })).unwrap_err();
    assert_eq!(list_err.code, ERR_SANDBOX_UNAVAILABLE);

    let invoke_err = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-loc", "tool_name": "read_file", "arguments": {} }),
    )
    .unwrap_err();
    assert_eq!(invoke_err.code, ERR_SANDBOX_UNAVAILABLE);

    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert!(pins.is_empty());
    assert_no_host_fallback_calls(&host);
}

#[test]
fn legacy_persisted_host_pins_fail_closed_until_unpinned() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    let cases = [
        ("s-flag", json!({ "session_id": "s-flag", "runtime_id": "podman", "service": "service.runtime.podman", "host_fallback": true, "pinned_at_ms": 1 })),
        ("s-empty-svc", json!({ "session_id": "s-empty-svc", "runtime_id": "podman", "service": "", "host_fallback": false, "pinned_at_ms": 1 })),
        ("s-local-rt", json!({ "session_id": "s-local-rt", "runtime_id": "local", "service": "service.runtime.local", "host_fallback": false, "pinned_at_ms": 1 })),
        ("s-host-rt", json!({ "session_id": "s-host-rt", "runtime_id": "host", "service": "service.runtime.host", "host_fallback": false, "pinned_at_ms": 1 })),
    ];

    for (sid, raw_pin) in cases {
        host.store.lock().unwrap().insert((NAMESPACE.to_owned(), pin_key(sid)), raw_pin);
        for (method, input) in [
            (METHOD_SANDBOX_ENSURE, json!({ "session_id": sid })),
            (METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": sid })),
            (METHOD_SANDBOX_INVOKE_TOOL, json!({ "session_id": sid, "tool_name": "read_file", "arguments": {} })),
            ("compute_status", json!({ "session_id": sid })),
            ("sleep_compute", json!({ "session_id": sid })),
        ] {
            assert_eq!(call(&host, method, input).unwrap_err().code, ERR_SANDBOX_UNAVAILABLE);
        }
        call(&host, "unpin_session", json!({ "session_id": sid })).unwrap();
        let recovered: SandboxEnsureRes =
            decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": sid })).unwrap()).unwrap();
        assert_eq!(recovered.runtime_id, "podman");
    }
    assert_no_host_fallback_calls(&host);
}

#[test]
fn legacy_persisted_host_pin_clears_without_backend_calls() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    host.store.lock().unwrap().insert(
        (NAMESPACE.to_owned(), pin_key("s-legacy-clear")),
        json!({ "session_id": "s-legacy-clear", "runtime_id": "local", "service": "service.runtime.local", "host_fallback": true, "pinned_at_ms": 1 }),
    );

    let cleared = call(&host, "clear", json!({ "session_id": "s-legacy-clear" })).unwrap();
    assert_eq!(cleared["cleared"], Value::Bool(true));
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert!(pins.is_empty());
    assert!(
        !host
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(_, method, _)| method == "clear"),
        "legacy host pin clear must not forward clear to a backend"
    );
    assert_no_host_fallback_calls(&host);
}

#[test]
fn invoke_tool_rejects_host_only_on_isolate_and_pinned_paths() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("cf-isolate", "service.runtime.cf_iso", RuntimeReadiness::Ready);
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    call(
        &host,
        "configure",
        json!({
            "isolate_first": true,
            "tiers": [
                { "runtime_id": "cf-isolate", "priority": 5, "enabled": true, "tier": "isolate" },
                { "runtime_id": "podman", "priority": 10, "enabled": true, "tier": "vm" }
            ]
        }),
    )
    .unwrap();

    host.calls.lock().unwrap().clear();
    let iso_err = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-iso-host", "tool_name": "read_file", "arguments": {}, "host_only": true }),
    )
    .unwrap_err();
    assert_eq!(iso_err.code, ERR_SANDBOX_UNAVAILABLE);
    assert!(host.calls.lock().unwrap().is_empty());

    call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-pin-host" })).unwrap();
    host.calls.lock().unwrap().clear();
    let pin_err = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-pin-host", "tool_name": "read_file", "arguments": {}, "host_only": true }),
    )
    .unwrap_err();
    assert_eq!(pin_err.code, ERR_SANDBOX_UNAVAILABLE);
    assert!(host.calls.lock().unwrap().is_empty());
}

#[test]
fn clear_and_unpin_evict_session_locks() {
    let host = FakeHost::default();
    let locks = SessionLocks::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    let dispatch = |method, input| run(api::dispatch(&host, &locks, SERVICE, method, input));

    dispatch(METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-clear" })).unwrap();
    assert_eq!(locks.len(), 1);
    dispatch("clear", json!({ "session_id": "s-clear" })).unwrap();
    assert_eq!(locks.len(), 0);

    dispatch(METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-unpin" })).unwrap();
    assert_eq!(locks.len(), 1);
    dispatch("unpin_session", json!({ "session_id": "s-unpin" })).unwrap();
    assert_eq!(locks.len(), 0);
}

#[test]
fn isolate_first_keeps_cheap_tools_off_vm_and_promotes_on_shell() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("cf-isolate", "service.runtime.cf_iso", RuntimeReadiness::Ready);
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    call(
        &host,
        "configure",
        json!({
            "isolate_first": true,
            "tiers": [
                { "runtime_id": "cf-isolate", "priority": 5, "enabled": true, "tier": "isolate" },
                { "runtime_id": "podman", "priority": 10, "enabled": true, "tier": "vm" }
            ]
        }),
    )
    .unwrap();

    let tools = call(&host, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "s-iso" })).unwrap();
    assert_eq!(tools["tools"][0]["name"], "run_command");
    let status: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-iso" })).unwrap()).unwrap();
    assert_eq!(status.state, ComputeState::None);
    assert_eq!(status.tier.as_deref(), Some("isolate"));

    let read = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-iso", "tool_name": "read_file", "arguments": { "path": "a.rs" } }),
    )
    .unwrap();
    assert_eq!(read["summary"], "service.runtime.cf_iso");
    let js = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-iso", "tool_name": "code_exec", "arguments": { "language": "js", "code": "1+1" } }),
    )
    .unwrap();
    assert_eq!(js["summary"], "service.runtime.cf_iso");
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert!(pins.is_empty());

    let shell = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-iso", "tool_name": "run_command", "arguments": { "command": "cargo test" } }),
    )
    .unwrap();
    assert_eq!(shell["summary"], "service.runtime.podman");

    let after = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-iso", "tool_name": "read_file", "arguments": { "path": "a.rs" } }),
    )
    .unwrap();
    assert_eq!(after["summary"], "service.runtime.podman");
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].runtime_id, "podman");
    assert_no_host_fallback_calls(&host);
}

#[test]
fn isolate_needs_vm_error_promotes_and_retries_transparently() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("cf-isolate", "service.runtime.cf_iso", RuntimeReadiness::Ready);
    host.add_runtime("boat", "service.runtime.boat", RuntimeReadiness::Ready);
    host.invoke_failures.lock().unwrap().insert(
        ("service.runtime.cf_iso".to_owned(), "run_command".to_owned()),
        ERR_NEEDS_VM.to_owned(),
    );
    call(
        &host,
        "configure",
        json!({
            "isolate_first": true,
            "vm_tools": [],
            "tiers": [
                { "runtime_id": "cf-isolate", "priority": 5, "enabled": true, "tier": "isolate" },
                { "runtime_id": "boat", "priority": 20, "enabled": true, "tier": "vm" }
            ]
        }),
    )
    .unwrap();

    let cheap = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-up", "tool_name": "read_file", "arguments": {} }),
    )
    .unwrap();
    assert_eq!(cheap["summary"], "service.runtime.cf_iso");
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert!(pins.is_empty());

    let promoted = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-up", "tool_name": "run_command", "arguments": { "command": "cargo build" } }),
    )
    .unwrap();
    assert_eq!(promoted["summary"], "service.runtime.boat");
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].runtime_id, "boat");
}

#[test]
fn non_js_code_exec_and_container_backend_hint_promote_to_vm() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("boat", "service.runtime.boat", RuntimeReadiness::Ready);
    configure_three_tiers(&host);

    let py = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-py", "tool_name": "code_exec", "arguments": { "language": "python", "code": "print(1)" } }),
    )
    .unwrap();
    assert_eq!(py["summary"], "service.runtime.boat");

    let hinted = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-hint", "tool_name": "read_file", "arguments": { "backend": "container" } }),
    )
    .unwrap();
    assert_eq!(hinted["summary"], "service.runtime.boat");
}

#[test]
fn disallowed_local_without_isolate_runtime_pins_vm_for_list_and_invoke() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    host.add_runtime("podman", "service.runtime.podman", RuntimeReadiness::Ready);
    call(
        &host,
        "configure",
        json!({
            "isolate_first": true,
            "fallback_local": false,
            "isolate_runtime_id": "cf-isolate",
            "tiers": [{ "runtime_id": "podman", "priority": 10, "enabled": true }]
        }),
    )
    .unwrap();

    let tools = call(&host, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "s-strict" })).unwrap();
    assert_eq!(tools["tools"][0]["name"], "run_command");
    let pins: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].runtime_id, "podman");

    let read = call(
        &host,
        METHOD_SANDBOX_INVOKE_TOOL,
        json!({ "session_id": "s-strict", "tool_name": "read_file", "arguments": { "path": "a.rs" } }),
    )
    .unwrap();
    assert_eq!(read["summary"], "service.runtime.podman");
    let turn_err = call(&host, "run_turn", json!({ "session_id": "s-strict" })).unwrap_err();
    assert_eq!(turn_err.code, "unsupported_direct_turn");
}

#[test]
fn unconfigured_policy_discovers_ready_runtimes_by_priority() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_764_633_600_000;
    let policy: crate::policy::RouterPolicy =
        decode(call(&host, "get_policy", Value::Null).unwrap()).unwrap();
    assert!(policy.isolate_first);
    assert!(policy.tiers.is_empty());

    host.add_runtime_with_priority(
        "local",
        "service.runtime.local",
        RuntimeReadiness::Ready,
        50,
    );
    host.add_runtime_with_priority(
        "host",
        "service.runtime.host",
        RuntimeReadiness::Ready,
        55,
    );
    host.add_runtime_with_priority(
        "cloudflare",
        "service.runtime.cloudflare",
        RuntimeReadiness::NeedsAuth,
        100,
    );
    let cap_empty: SandboxCapacityRes =
        decode(call(&host, METHOD_SANDBOX_CAPACITY, Value::Null).unwrap()).unwrap();
    assert!(!cap_empty.healthy);
    let err = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s0" })).unwrap_err();
    assert_eq!(err.code, ERR_SANDBOX_UNAVAILABLE);

    host.add_runtime_with_priority("boat", "service.runtime.boat", RuntimeReadiness::Ready, 60);
    host.add_runtime_with_priority("incus", "service.runtime.incus", RuntimeReadiness::Ready, 70);
    let cap_ready: SandboxCapacityRes =
        decode(call(&host, METHOD_SANDBOX_CAPACITY, Value::Null).unwrap()).unwrap();
    assert!(cap_ready.healthy);

    let first: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s1" })).unwrap()).unwrap();
    assert_eq!(first.runtime_id, "incus");

    host.set_capacity("service.runtime.incus", Some(0), true);
    let second: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s2" })).unwrap()).unwrap();
    assert_eq!(second.runtime_id, "boat");
}
