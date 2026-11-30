use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use dyna_images_core::{BuildLease, base64_decode};
use dyna_compute_hosts_contracts::{ComputeHost, HostExecReq, HostExecRes, ListComputeHostsRes};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use nacho_contracts::timer::ScheduleTimerReq;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{
    BUILD_LOCK_PREFIX, ID, NAMESPACE, PROVIDES, REQUIRES, SERVICE, TOPIC_RECONCILE, VERSION,
    build_lock_key,
};
use crate::reconcile;

#[derive(Default)]
struct MockState {
    kv: BTreeMap<(String, String), (Value, u64)>,
    kv_reads: Vec<String>,
    hosts: Vec<ComputeHost>,
    existing_images: BTreeSet<(String, String)>,
    exec_calls: Vec<HostExecReq>,
    timer_calls: Vec<ScheduleTimerReq>,
    fail_build_stderr: Option<String>,
}

struct MockHost {
    now: AtomicU64,
    state: Mutex<MockState>,
}

impl MockHost {
    fn new(now_secs: u64) -> Self {
        Self {
            now: AtomicU64::new(now_secs),
            state: Mutex::new(MockState::default()),
        }
    }

    fn set_now(&self, secs: u64) {
        self.now.store(secs, Ordering::SeqCst);
    }

    fn add_host(&self, id: &str, reachable: bool) {
        self.state.lock().unwrap().hosts.push(ComputeHost {
            id: id.to_owned(),
            plugin_id: "test".to_owned(),
            service: "service.test".to_owned(),
            label: id.to_owned(),
            cpu_milli_total: 4000,
            cpu_milli_free: 4000,
            memory_mb_total: 8192,
            memory_mb_free: 8192,
            agents_enabled: true,
            reachable,
        });
    }

    fn add_existing_image(&self, host_id: &str, tag: &str) {
        self.state
            .lock()
            .unwrap()
            .existing_images
            .insert((host_id.to_owned(), tag.to_owned()));
    }

    fn put_lease(&self, lease: &BuildLease) {
        let key = build_lock_key(&lease.host_id);
        let mut st = self.state.lock().unwrap();
        let ver = st
            .kv
            .get(&(NAMESPACE.to_owned(), key.clone()))
            .map_or(0, |(_, v)| *v)
            + 1;
        st.kv.insert(
            (NAMESPACE.to_owned(), key),
            (serde_json::to_value(lease).unwrap(), ver),
        );
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut st = self.state.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                st.kv_reads.push(req.key.clone());
                let res = match st.kv.get(&(req.namespace, req.key)) {
                    Some((val, ver)) => KvGetRes {
                        value: Some(val.clone()),
                        version: *ver,
                    },
                    None => KvGetRes {
                        value: None,
                        version: 0,
                    },
                };
                Ok(serde_json::to_value(res).unwrap())
            }
            "kv_list" => {
                let req: KvListReq = serde_json::from_value(input).unwrap();
                let entries = st
                    .kv
                    .iter()
                    .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                    .map(|((_, k), (v, _))| KvEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                Ok(serde_json::to_value(KvListRes { entries }).unwrap())
            }
            "kv_batch" => Ok(serde_json::to_value(apply_batch(&mut st, input)).unwrap()),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut st = self.state.lock().unwrap();
        match method {
            "list" => {
                let res = ListComputeHostsRes {
                    hosts: st.hosts.clone(),
                };
                Ok(serde_json::to_value(res).unwrap())
            }
            "exec" => {
                let req: HostExecReq = serde_json::from_value(input).unwrap();
                st.exec_calls.push(req.clone());
                let res = run_mock_exec(&mut st, &req);
                Ok(serde_json::to_value(res).unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }
}

fn apply_batch(st: &mut MockState, input: Value) -> KvBatchRes {
    let req: KvBatchReq = serde_json::from_value(input).unwrap();
    for op in &req.ops {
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
        if let Some(exp) = expected {
            let actual = st.kv.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
            if actual != exp {
                return KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: Vec::new(),
                };
            }
        }
    }
    let mut versions = Vec::new();
    for op in req.ops {
        match op {
            KvBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } => {
                let next = st
                    .kv
                    .get(&(namespace.clone(), key.clone()))
                    .map_or(0, |(_, v)| *v)
                    + 1;
                st.kv.insert((namespace, key), (value, next));
                versions.push(next);
            }
            KvBatchOp::Delete { namespace, key, .. } => {
                st.kv.remove(&(namespace, key));
                versions.push(0);
            }
        }
    }
    KvBatchRes {
        applied: true,
        versions,
        conflicts: Vec::new(),
    }
}

fn run_mock_exec(st: &mut MockState, req: &HostExecReq) -> HostExecRes {
    if req.argv.len() == 4 && req.argv[0] == "podman" && req.argv[1] == "image" {
        let tag = &req.argv[3];
        let exists = st.existing_images.contains(&(req.host_id.clone(), tag.clone()))
            || st
                .existing_images
                .contains(&(req.host_id.clone(), format!("localhost/{tag}")));
        return HostExecRes {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: if exists { 0 } else { 1 },
        };
    }
    if req.argv.first().map(String::as_str) == Some("sh") {
        if let Some(stderr) = st.fail_build_stderr.clone() {
            return HostExecRes {
                stdout: String::new(),
                stderr,
                exit_code: 1,
            };
        }
        if let Some(tag) = extract_built_tag(&req.argv[2]) {
            st.existing_images
                .insert((req.host_id.clone(), format!("localhost/{tag}")));
        }
        return HostExecRes {
            stdout: "built\n".to_owned(),
            stderr: String::new(),
            exit_code: 0,
        };
    }
    if req.argv.get(1).map(String::as_str) == Some("images") {
        let lines: Vec<String> = st
            .existing_images
            .iter()
            .filter(|(h, _)| h == &req.host_id)
            .map(|(_, t)| t.clone())
            .collect();
        return HostExecRes {
            stdout: lines.join("\n"),
            stderr: String::new(),
            exit_code: 0,
        };
    }
    if req.argv.get(1).map(String::as_str) == Some("rmi") {
        if let Some(tag) = req.argv.get(3) {
            st.existing_images.remove(&(req.host_id.clone(), tag.clone()));
        }
        return HostExecRes {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        };
    }
    HostExecRes {
        stdout: String::new(),
        stderr: "unexpected command".to_owned(),
        exit_code: 1,
    }
}

impl Host for MockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            match service {
                services::STORAGE => self.handle_storage(method, input),
                dyna_compute_hosts_contracts::COMPUTE_HOSTS => self.handle_compute(method, input),
                services::TIMER => {
                    if method == "schedule" {
                        let req: ScheduleTimerReq = serde_json::from_value(input).unwrap();
                        self.state.lock().unwrap().timer_calls.push(req);
                    }
                    Ok(Value::Null)
                }
                _ => Err(HostError::new("unknown_service", service)),
            }
        })
    }

    fn now_secs(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

async fn call_api(host: &MockHost, method: &str, input: Value) -> Result<Value, HostError> {
    api::dispatch(host, Some("dyna.ci"), SERVICE, method, input).await
}

#[tokio::test]
async fn caller_policy_enforces_explicit_allowlists_and_fails_closed() {
    let host = MockHost::new(1_000);
    for method in ["define", "remove", "build", "prune_host", "list", "status"] {
        let err = api::dispatch(&host, None, SERVICE, method, Value::Null)
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }
    for caller in ["evil.plugin", "dyna.other"] {
        for method in ["define", "remove", "build", "prune_host"] {
            let err = api::dispatch(&host, Some(caller), SERVICE, method, Value::Null)
                .await
                .unwrap_err();
            assert_eq!(err.code, "forbidden");
        }
        let ok = api::dispatch(&host, Some(caller), SERVICE, "list", Value::Null).await;
        assert!(ok.is_ok());
    }
    for caller in ["dyna.ci", "dyna.rooms", "dyna.runtime-podman"] {
        let res = api::dispatch(
            &host,
            Some(caller),
            SERVICE,
            "remove",
            json!({ "name": "missing" }),
        )
        .await;
        assert!(res.is_ok());
    }
}

#[tokio::test]
async fn define_list_get_remove_and_split_kv_reads() {
    let host = MockHost::new(1_000);
    let def = call_api(
        &host,
        "define",
        json!({
            "name": "rust",
            "scope": "room_a",
            "files": {
                "Containerfile": { "content": "ARG DYNA_BASE\nFROM ${DYNA_BASE}\nRUN true\n" },
                "setup.sh": { "content": "#!/bin/sh\n", "executable": true }
            },
            "base": { "image_ref_or_name": "dyna-base:v1", "build_arg": "DYNA_BASE" }
        }),
    )
    .await
    .unwrap();
    assert!(def["tag"].as_str().unwrap().starts_with("dyna-img-rust:"));
    assert_eq!(host.state.lock().unwrap().timer_calls.len(), 1);

    host.state.lock().unwrap().kv_reads.clear();
    let listed = call_api(&host, "list", json!({ "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(listed["images"].as_array().unwrap().len(), 1);
    let got = call_api(&host, "get", json!({ "name": "rust", "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(got["definition"]["name"], "rust");
    let status = call_api(&host, "status", json!({ "scope": "room_a" }))
        .await
        .unwrap();
    assert!(status["builds"].as_array().unwrap().is_empty());
    assert!(
        host.state
            .lock()
            .unwrap()
            .kv_reads
            .iter()
            .all(|k| !k.starts_with("files:"))
    );

    let removed = call_api(&host, "remove", json!({ "name": "rust", "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(removed["removed"], true);
    let removed_again = call_api(&host, "remove", json!({ "name": "rust", "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(removed_again["removed"], false);
}

#[tokio::test]
async fn ensure_is_non_blocking_and_respects_verify_on_host() {
    let host = MockHost::new(1_000);
    let def = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "files": { "Containerfile": { "content": "FROM alpine:3.20\n" } }
        }),
    )
    .await
    .unwrap();
    let tag = def["tag"].as_str().unwrap().to_owned();
    host.state.lock().unwrap().timer_calls.clear();

    let missing = call_api(
        &host,
        "ensure",
        json!({ "name": "ci-runner", "host_id": "h1" }),
    )
    .await
    .unwrap();
    assert_eq!(missing["ready"], false);
    assert_eq!(missing["state"], "missing");
    assert_eq!(missing["image_ref"], tag);
    assert!(host.state.lock().unwrap().exec_calls.is_empty());
    assert_eq!(host.state.lock().unwrap().timer_calls.len(), 1);

    let built = call_api(
        &host,
        "build",
        json!({ "name": "ci-runner", "host_id": "h1" }),
    )
    .await
    .unwrap();
    assert_eq!(built["built"], true);

    host.state.lock().unwrap().exec_calls.clear();
    let ready = call_api(
        &host,
        "ensure",
        json!({ "name": "ci-runner", "host_id": "h1" }),
    )
    .await
    .unwrap();
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["state"], "ready");
    assert!(host.state.lock().unwrap().exec_calls.is_empty());

    host.state.lock().unwrap().existing_images.clear();
    let verified_missing = call_api(
        &host,
        "ensure",
        json!({ "name": "ci-runner", "host_id": "h1", "verify_on_host": true }),
    )
    .await
    .unwrap();
    assert_eq!(verified_missing["ready"], false);
    assert_eq!(verified_missing["state"], "missing");
}

#[tokio::test]
async fn build_noop_when_exists_else_pipes_base64_tar_and_records_errors() {
    let host = MockHost::new(2_000);
    let def = call_api(
        &host,
        "define",
        json!({
            "name": "tool",
            "files": {
                "Containerfile": { "content": "ARG DYNA_BASE\nFROM ${DYNA_BASE}\n" },
                "run.sh": { "content": "echo ok\n", "executable": true }
            },
            "base": { "image_ref_or_name": "dyna-base:1", "build_arg": "DYNA_BASE" }
        }),
    )
    .await
    .unwrap();
    let tag = def["tag"].as_str().unwrap().to_owned();

    host.add_existing_image("h1", &tag);
    let noop = call_api(&host, "build", json!({ "name": "tool", "host_id": "h1" }))
        .await
        .unwrap();
    assert_eq!(noop["built"], false);
    assert_eq!(noop["image_ref"], tag);

    let built = call_api(&host, "build", json!({ "name": "tool", "host_id": "h2" }))
        .await
        .unwrap();
    assert_eq!(built["built"], true);
    let execs = host.state.lock().unwrap().exec_calls.clone();
    let build_call = execs
        .iter()
        .find(|e| e.host_id == "h2" && e.argv[0] == "sh")
        .unwrap();
    assert!(build_call.argv[2].contains("base64 -d | tar -xf - -C \"$d\" && podman build"));
    assert!(build_call.argv[2].contains("--build-arg 'DYNA_BASE=dyna-base:1'"));
    assert!(build_call.argv[2].contains("-f \"$d/Containerfile\" \"$d\""));
    let tar = base64_decode(build_call.stdin.as_deref().unwrap()).unwrap();
    assert_eq!(tar.len() % 512, 0);
    assert!(tar.starts_with(b"Containerfile\0"));

    host.state.lock().unwrap().fail_build_stderr = Some("step failed\nmore detail".to_owned());
    let err = call_api(&host, "build", json!({ "name": "tool", "host_id": "h3" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "build_failed");
    assert_eq!(err.message, "step failed");
    let status = call_api(&host, "status", json!({ "host_id": "h3" }))
        .await
        .unwrap();
    assert_eq!(status["builds"][0]["last_error"], "step failed");
    assert!(status["active_leases"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn per_host_cas_lease_blocks_contention_and_expires_by_ttl() {
    let host = MockHost::new(1_000);
    let def = call_api(
        &host,
        "define",
        json!({
            "name": "img-a",
            "files": { "Containerfile": { "content": "FROM alpine\n" } }
        }),
    )
    .await
    .unwrap();
    let tag = def["tag"].as_str().unwrap().to_owned();
    host.put_lease(&BuildLease {
        host_id: "h1".to_owned(),
        holder_id: "other-builder".to_owned(),
        scope: "global".to_owned(),
        name: "img-a".to_owned(),
        tag: tag.clone(),
        acquired_at_secs: 950,
        expires_at_secs: 1_050,
    });

    let ens = call_api(&host, "ensure", json!({ "name": "img-a", "host_id": "h1" }))
        .await
        .unwrap();
    assert_eq!(ens["state"], "building");
    let busy = call_api(&host, "build", json!({ "name": "img-a", "host_id": "h1" }))
        .await
        .unwrap_err();
    assert_eq!(busy.code, "host_busy");

    host.set_now(1_051);
    let built = call_api(&host, "build", json!({ "name": "img-a", "host_id": "h1" }))
        .await
        .unwrap();
    assert_eq!(built["built"], true);
    let lease_left = host
        .state
        .lock()
        .unwrap()
        .kv
        .keys()
        .any(|(_, k)| k.starts_with(BUILD_LOCK_PREFIX));
    assert!(!lease_left);
}

#[tokio::test]
async fn base_redefinition_invalidates_layer_and_reconcile_rebuilds() {
    let host = MockHost::new(3_000);
    host.add_host("h1", true);
    host.add_host("h2", false);
    call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "files": { "Containerfile": { "content": "FROM alpine:3.20\n" } }
        }),
    )
    .await
    .unwrap();
    let layer1 = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "scope": "room_a",
            "files": { "Containerfile": { "content": "ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\n" } },
            "base": { "image_ref_or_name": "ci-runner", "build_arg": "DYNA_CI_BASE", "scope": "global" }
        }),
    )
    .await
    .unwrap();
    reconcile::on_event(&host, dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED)
        .await
        .unwrap();
    let st1 = call_api(&host, "status", json!({ "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(st1["builds"].as_array().unwrap().len(), 1);
    assert_eq!(st1["builds"][0]["host_id"], "h1");
    assert_eq!(st1["builds"][0]["current"], true);

    call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "files": { "Containerfile": { "content": "FROM alpine:3.21\n" } }
        }),
    )
    .await
    .unwrap();
    let st2 = call_api(&host, "status", json!({ "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(st2["builds"][0]["current"], false);
    assert_ne!(st2["builds"][0]["wanted_tag"], layer1["tag"]);

    reconcile::on_event(&host, TOPIC_RECONCILE).await.unwrap();
    let st3 = call_api(&host, "status", json!({ "scope": "room_a" }))
        .await
        .unwrap();
    assert_eq!(st3["builds"][0]["current"], true);
}

#[tokio::test]
async fn prune_host_removes_only_stale_matching_tags() {
    let host = MockHost::new(3_000);
    host.add_existing_image("h1", "localhost/dyna-img-ci-runner:old1");
    host.add_existing_image("h1", "localhost/dyna-img-ci-runner:keep1");
    host.add_existing_image("h1", "localhost/other-image:latest");
    let pruned = call_api(
        &host,
        "prune_host",
        json!({
            "host_id": "h1",
            "name_prefix": "ci-runner:",
            "keep_tags": ["dyna-img-ci-runner:keep1"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        pruned["removed"],
        json!(["localhost/dyna-img-ci-runner:old1"])
    );
}

fn extract_built_tag(cmd: &str) -> Option<String> {
    let after = cmd.split(" -t '").nth(1)?;
    let tag = after.split('\'').next()?;
    Some(tag.to_owned())
}

#[tokio::test]
async fn building_room_layer_preserves_global_and_other_room_tags() {
    let host = MockHost::new(4_000);
    let global = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "files": { "Containerfile": { "content": "FROM alpine:3.20\n" } }
        }),
    )
    .await
    .unwrap();
    let room_a = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "scope": "room_a",
            "files": { "Containerfile": { "content": "ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\nRUN echo a\n" } },
            "base": { "image_ref_or_name": "ci-runner", "build_arg": "DYNA_CI_BASE", "scope": "global" }
        }),
    )
    .await
    .unwrap();
    let room_b = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "scope": "room_b",
            "files": { "Containerfile": { "content": "ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\nRUN echo b\n" } },
            "base": { "image_ref_or_name": "ci-runner", "build_arg": "DYNA_CI_BASE", "scope": "global" }
        }),
    )
    .await
    .unwrap();
    call_api(&host, "build", json!({ "name": "ci-runner", "host_id": "h1" }))
        .await
        .unwrap();
    call_api(&host, "build", json!({ "name": "ci-runner", "scope": "room_b", "host_id": "h1" }))
        .await
        .unwrap();
    call_api(&host, "build", json!({ "name": "ci-runner", "scope": "room_a", "host_id": "h1" }))
        .await
        .unwrap();
    let existing = host.state.lock().unwrap().existing_images.clone();
    for tag in [global["tag"].as_str().unwrap(), room_a["tag"].as_str().unwrap(), room_b["tag"].as_str().unwrap()] {
        assert!(existing.contains(&("h1".to_owned(), format!("localhost/{tag}"))), "missing {tag}");
    }
}

#[tokio::test]
async fn ensure_pending_layer_builds_base_before_layer_on_reconcile() {
    let host = MockHost::new(5_000);
    host.add_host("h1", true);
    let base = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "files": { "Containerfile": { "content": "FROM alpine:3.20\n" } }
        }),
    )
    .await
    .unwrap();
    let layer = call_api(
        &host,
        "define",
        json!({
            "name": "ci-runner",
            "scope": "room_a",
            "files": { "Containerfile": { "content": "ARG DYNA_CI_BASE\nFROM ${DYNA_CI_BASE}\nRUN true\n" } },
            "base": { "image_ref_or_name": "ci-runner", "build_arg": "DYNA_CI_BASE", "scope": "" }
        }),
    )
    .await
    .unwrap();
    let ens = call_api(
        &host,
        "ensure",
        json!({ "name": "ci-runner", "scope": "room_a", "host_id": "h1" }),
    )
    .await
    .unwrap();
    assert_eq!(ens["state"], "missing");
    reconcile::on_event(&host, TOPIC_RECONCILE).await.unwrap();
    let build_tags: Vec<String> = host
        .state
        .lock()
        .unwrap()
        .exec_calls
        .iter()
        .filter(|e| e.argv.first().map(String::as_str) == Some("sh"))
        .filter_map(|e| extract_built_tag(&e.argv[2]))
        .collect();
    assert_eq!(
        build_tags,
        vec![
            base["tag"].as_str().unwrap().to_owned(),
            layer["tag"].as_str().unwrap().to_owned(),
        ]
    );
}

#[tokio::test]
async fn manifest_constants_and_cancel_timers_are_wired() {
    assert_eq!(ID, "dyna.images");
    assert_eq!(VERSION, "0.1.0");
    assert_eq!(PROVIDES, [SERVICE]);
    assert_eq!(REQUIRES, [services::STORAGE, dyna_compute_hosts_contracts::COMPUTE_HOSTS]);
    let host = MockHost::new(100);
    reconcile::cancel_timers(&host).await;
}
