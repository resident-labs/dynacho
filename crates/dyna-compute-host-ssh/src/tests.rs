#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use dyna_compute_hosts_contracts::{ComputeHost, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvPutReq};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, SERVICE};
use crate::native::ComputeHostSshNativePlugin;
use crate::shell;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    registered: Mutex<BTreeMap<String, ComputeHost>>,
    shell_commands: Mutex<Vec<ShellRunReq>>,
    emitted: Mutex<Vec<(String, Value)>>,
    fail_ssh_targets: Mutex<Vec<String>>,
    probe_stdout_override: Mutex<Option<String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "register") => {
                let host: ComputeHost = decode(input.get("host").cloned().unwrap_or(Value::Null))?;
                self.registered
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(host.id.clone(), host);
                Ok(Value::Null)
            }
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "unregister") => {
                if let Some(id) = input.get("id").and_then(Value::as_str) {
                    self.registered
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .remove(id);
                }
                Ok(Value::Null)
            }
            (services::SHELL_LOCAL, "run") => self.shell_run(input),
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

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        let mut store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let next = store
            .get(&(request.namespace.clone(), request.key.clone()))
            .map_or(1, |(_, v)| v + 1);
        store.insert((request.namespace, request.key), (request.value, next));
        Ok(Value::Null)
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let request: KvBatchReq = decode(input)?;
        let mut store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let mut versions = Vec::with_capacity(request.ops.len());
        for op in &request.ops {
            let (ns, key, expected) = match op {
                KvBatchOp::Put { namespace, key, expected_version, .. }
                | KvBatchOp::Delete { namespace, key, expected_version } => {
                    (namespace, key, *expected_version)
                }
            };
            let actual = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
            if let Some(exp) = expected
                && exp != actual
            {
                return Ok(serde_json::to_value(KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: vec![KvConflict {
                        namespace: ns.clone(),
                        key: key.clone(),
                        expected_version: exp,
                        actual_version: actual,
                    }],
                })
                .expect("serialize"));
            }
        }
        for op in request.ops {
            match op {
                KvBatchOp::Put { namespace, key, value, .. } => {
                    let next = store.get(&(namespace.clone(), key.clone())).map_or(1, |(_, v)| v + 1);
                    store.insert((namespace, key), (value, next));
                    versions.push(next);
                }
                KvBatchOp::Delete { namespace, key, .. } => {
                    store.remove(&(namespace, key));
                    versions.push(0);
                }
            }
        }
        Ok(serde_json::to_value(KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
        .expect("serialize"))
    }

    fn shell_run(&self, input: Value) -> Result<Value, HostError> {
        let req: ShellRunReq = decode(input)?;
        let cmd = req.command.clone();
        self.shell_commands
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(req);
        let fail_targets = self
            .fail_ssh_targets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if fail_targets.iter().any(|t| cmd.contains(t)) {
            return Ok(serde_json::to_value(ShellRunRes {
                stdout: String::new(),
                stderr: "ssh: connect failed".to_owned(),
                exit_code: 255,
            })
            .expect("serialize"));
        }
        if cmd.contains("/proc/meminfo") {
            let stdout = self
                .probe_stdout_override
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "8\nMemTotal: 16777216\nMemAvailable: 12582912\n".to_owned());
            return Ok(serde_json::to_value(ShellRunRes {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
            .expect("serialize"));
        }
        Ok(serde_json::to_value(ShellRunRes {
            stdout: "hello\n".to_owned(),
            stderr: "warn\n".to_owned(),
            exit_code: 0,
        })
        .expect("serialize"))
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }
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
    block_on(api::dispatch(host, SERVICE, method, input))
}

#[test]
fn shell_quoting_escapes_spaces_single_quotes_and_metacharacters() {
    assert_eq!(shell::quote("simple"), "'simple'");
    assert_eq!(shell::quote("a b; $(rm -rf /)"), "'a b; $(rm -rf /)'");
    assert_eq!(shell::quote("it's"), "'it'\\''s'");
    let cmd = shell::ssh_command(
        "ops@worker-1",
        &["echo".to_owned(), "it's $HOME".to_owned()],
    );
    assert!(cmd.starts_with("ssh -o BatchMode=yes "));
    assert!(cmd.contains("'ops@worker-1' -- "));
}

#[test]
fn parse_probe_output_extracts_linux_and_macos_capacity() {
    let linux = "16\nMemTotal: 65536000\nMemAvailable: 32768000\n";
    assert_eq!(shell::parse_probe_output(linux), Some((16_000, 64_000, 32_000)));

    let macos = concat!(
        "10\n",
        "MemBytes: 17179869184\n",
        "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n",
        "Pages free:                               131072.\n",
        "Pages inactive:                           131072.\n",
        "Pages speculative:                         65536.\n",
    );
    assert_eq!(shell::parse_probe_output(macos), Some((10_000, 16_384, 5_120)));
    assert!(shell::parse_probe_output("garbage").is_none());
}

#[test]
fn add_host_validates_id_and_ssh_target() {
    let host = FakeHost::default();
    let bad_local = call(
        &host,
        "add_host",
        json!({ "id": "local", "label": "Local", "ssh_target": "user@host" }),
    )
    .expect_err("local rejected");
    assert_eq!(bad_local.code, "invalid_request");

    let bad_dash = call(
        &host,
        "add_host",
        json!({ "id": "arch", "label": "Arch", "ssh_target": "-oProxyCommand=evil" }),
    )
    .expect_err("leading dash rejected");
    assert_eq!(bad_dash.code, "invalid_request");

    let bad_space = call(
        &host,
        "add_host",
        json!({ "id": "arch", "label": "Arch", "ssh_target": "user@host extra" }),
    )
    .expect_err("whitespace rejected");
    assert_eq!(bad_space.code, "invalid_request");
}

#[test]
fn mount_is_inert_until_configured_and_handles_unreachable_and_unknown_capacity() {
    let host = FakeHost::default();
    host.fail_ssh_targets
        .lock()
        .unwrap()
        .push("ops@offline".to_owned());

    block_on(api::mount(&host)).expect("inert mount");
    assert!(host.shell_commands.lock().unwrap().is_empty());
    assert!(host.registered.lock().unwrap().is_empty());

    let local: ComputeHost = decode(call(&host, "enable_local", Value::Null).expect("enable"))
        .expect("decode");
    assert!(local.reachable);
    assert!(!local.agents_enabled);
    assert_eq!(local.cpu_milli_total, 8000);
    assert_eq!(local.memory_mb_total, 16384);
    assert_eq!(local.memory_mb_free, 12288);

    let offline: ComputeHost = decode(
        call(
            &host,
            "add_host",
            json!({ "id": "offline", "label": "Offline", "ssh_target": "ops@offline" }),
        )
        .expect("add offline"),
    )
    .expect("decode");
    assert!(!offline.reachable);
    assert_eq!(offline.cpu_milli_total, 0);

    *host.probe_stdout_override.lock().unwrap() = Some("unrecognized os output\n".to_owned());
    let unknown: ComputeHost = decode(
        call(
            &host,
            "add_host",
            json!({ "id": "bsd", "label": "BSD", "ssh_target": "ops@bsd" }),
        )
        .expect("add bsd"),
    )
    .expect("decode");
    assert!(unknown.reachable);
    assert_eq!(unknown.cpu_milli_total, 0);
    assert_eq!(unknown.memory_mb_total, 0);
}

#[test]
fn exec_runs_local_and_ssh_and_emits_exec_output() {
    let host = FakeHost::default();
    let _ = call(
        &host,
        "add_host",
        json!({ "id": "worker-1", "label": "Worker 1", "ssh_target": "ops@worker-1" }),
    )
    .expect("add worker-1");

    let local_res: HostExecRes = decode(
        call(
            &host,
            "exec",
            json!({
                "host_id": "local",
                "argv": ["echo", "hi"],
                "stdin": "payload\n",
                "stream_session_id": "s1"
            }),
        )
        .expect("local exec"),
    )
    .expect("decode");
    assert_eq!(local_res.exit_code, 0);
    assert_eq!(local_res.stdout, "hello\n");

    let ssh_res: HostExecRes = decode(
        call(
            &host,
            "exec",
            json!({
                "host_id": "worker-1",
                "argv": ["podman", "ps"]
            }),
        )
        .expect("ssh exec"),
    )
    .expect("decode");
    assert_eq!(ssh_res.exit_code, 0);

    let cmds = host.shell_commands.lock().unwrap();
    let last_cmd = &cmds[cmds.len() - 1].command;
    assert!(last_cmd.starts_with("ssh -o BatchMode=yes "));
    assert!(last_cmd.contains("'ops@worker-1' -- "));

    let emitted = host.emitted.lock().unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].0, topics::EXEC_OUTPUT);
    assert_eq!(emitted[0].1.get("stream").and_then(Value::as_str), Some("stdout"));
    assert_eq!(emitted[1].1.get("stream").and_then(Value::as_str), Some("stderr"));
}

#[test]
fn get_target_returns_none_for_local_and_some_for_ssh() {
    let host = FakeHost::default();
    let _ = call(
        &host,
        "add_host",
        json!({ "id": "worker-1", "label": "Worker 1", "ssh_target": "ops@worker-1" }),
    )
    .expect("add worker-1");

    let local = call(&host, "get_target", json!({ "host_id": "local" })).expect("local");
    assert!(local.get("ssh_target").is_none());

    let worker = call(&host, "get_target", json!({ "host_id": "worker-1" })).expect("worker");
    assert_eq!(
        worker.get("ssh_target").and_then(Value::as_str),
        Some("ops@worker-1")
    );
}

#[test]
fn native_manifest_matches_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = ComputeHostSshNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.provides, vec![SERVICE.to_owned()]);
    assert_eq!(
        manifest.requires,
        vec![
            services::STORAGE.to_owned(),
            dyna_compute_hosts_contracts::COMPUTE_HOSTS.to_owned(),
            services::SHELL_LOCAL.to_owned()
        ]
    );
}

#[test]
fn caller_policy_is_enforced_before_dispatch_and_fails_closed() {
    use nacho_kernel::PluginInstance;
    let plugin = ComputeHostSshNativePlugin::new();
    let call = |caller: Option<&str>, method: &str| {
        block_on(plugin.invoke_service_from(
            caller,
            crate::manifest::SERVICE,
            method,
            nacho_kernel::Payload::empty(),
        ))
        .map(|_| ())
        .unwrap_err()
    };
    let denied = |caller: Option<&str>, method: &str| {
        let err = call(caller, method);
        assert!(
            err.to_string().contains("not permitted")
                || err.to_string().contains("caller identity"),
            "{caller:?} {method}: {err}"
        );
    };
    let allowed = |caller: &str, method: &str| {
        assert!(
            call(Some(caller), method)
                .to_string()
                .contains("not mounted"),
            "{caller} {method}"
        );
    };
    for method in [
        "add_host",
        "add_local",
        "enable_local",
        "remove_host",
        "refresh",
        "list_configs",
        "get_target",
        "exec",
    ] {
        denied(None, method);
        denied(Some("evil.plugin"), method);
    }
    denied(Some("evil.plugin"), "nonexistent");
    denied(Some("dyna.runtime-podman"), "exec");
    denied(Some("dyna.ci"), "get_target");
    allowed("dyna.compute-hosts", "exec");
    allowed("dyna.runtime-podman", "get_target");
    allowed("dyna.sharedfs", "get_target");
    allowed("dyna.owner", "add_host");
    allowed("dyna.ui", "refresh");
    allowed("dyna.owner", "list_configs");
}
