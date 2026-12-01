#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_compute_hosts_contracts::{
    COMPUTE_HOSTS, ComputeHost, ForwardCheckRes, ForwardOpenRes, ForwardSpec, HostExecRes,
    HostReservation, ListComputeHostsRes, ListReservationsRes,
};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, decode};
use crate::manifest::{
    AGENTS_OVERRIDES_KEY, CONFIGS_KEY, HOSTS_KEY, LEGACY_SSH_NAMESPACE, LOCAL_ENABLED_KEY,
    NAMESPACE, TOPIC_FORWARD_SWEEP,
};
use crate::shell;
use crate::ssh::SshHostConfig;

mod forward_tests;
mod ui;

type ShellHandler = Box<dyn Fn(&ShellRunReq) -> ShellRunRes + Send + Sync>;

pub(crate) struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    emitted: Mutex<Vec<String>>,
    now: Mutex<u64>,
    shell_handler: Mutex<Option<ShellHandler>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            emitted: Mutex::new(Vec::new()),
            now: Mutex::new(1_000),
            shell_handler: Mutex::new(None),
        }
    }
}

impl FakeHost {
    pub(crate) fn set_now(&self, secs: u64) {
        *self.now.lock().unwrap() = secs;
    }

    pub(crate) fn put_kv(&self, namespace: &str, key: &str, value: Value) {
        self.kv
            .lock()
            .unwrap()
            .insert((namespace.to_owned(), key.to_owned()), value);
    }

    pub(crate) fn get_kv(&self, namespace: &str, key: &str) -> Option<Value> {
        self.kv
            .lock()
            .unwrap()
            .get(&(namespace.to_owned(), key.to_owned()))
            .cloned()
    }

    pub(crate) fn set_shell<F>(&self, handler: F)
    where
        F: Fn(&ShellRunReq) -> ShellRunRes + Send + Sync + 'static,
    {
        *self.shell_handler.lock().unwrap() = Some(Box::new(handler));
    }

    pub(crate) fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn shell_commands(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, m, _)| s == services::SHELL_LOCAL && m == "run")
            .filter_map(|(_, _, v)| v.get("command").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    pub(crate) fn emitted(&self) -> Vec<String> {
        self.emitted.lock().unwrap().clone()
    }

    fn run_shell(&self, input: Value) -> Result<Value, HostError> {
        let req: ShellRunReq = decode(input)?;
        let res = if let Some(handler) = self.shell_handler.lock().unwrap().as_ref() {
            handler(&req)
        } else {
            default_probe_res(&req)
        };
        Ok(serde_json::to_value(res).unwrap())
    }
}

fn default_probe_res(req: &ShellRunReq) -> ShellRunRes {
    if req.command.contains("/proc/meminfo") {
        return ShellRunRes {
            stdout: "4\nMemTotal: 8388608 kB\nMemAvailable: 8388608 kB\n".to_owned(),
            stderr: String::new(),
            exit_code: 0,
        };
    }
    ShellRunRes {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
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
                let ns = input["namespace"].as_str().unwrap_or_default().to_owned();
                let key = input["key"].as_str().unwrap_or_default().to_owned();
                let value = self.kv.lock().unwrap().get(&(ns, key)).cloned();
                Ok(json!({ "value": value }))
            }
            (services::STORAGE, "kv_put") => {
                let ns = input["namespace"].as_str().unwrap_or_default().to_owned();
                let key = input["key"].as_str().unwrap_or_default().to_owned();
                self.kv.lock().unwrap().insert((ns, key), input["value"].clone());
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_delete") => {
                let ns = input["namespace"].as_str().unwrap_or_default().to_owned();
                let key = input["key"].as_str().unwrap_or_default().to_owned();
                self.kv.lock().unwrap().remove(&(ns, key));
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_list") => {
                let ns = input["namespace"].as_str().unwrap_or_default();
                let prefix = input["prefix"].as_str().unwrap_or_default();
                let entries: Vec<Value> = self
                    .kv
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
                    .map(|((_, k), v)| json!({ "key": k, "value": v }))
                    .collect();
                Ok(json!({ "entries": entries }))
            }
            (services::SHELL_LOCAL, "run") => self.run_shell(input),
            (services::TIMER, "schedule" | "cancel_owner") => Ok(Value::Null),
            ("service.ui.shell", "register_slot_provider" | "unregister_plugin") => Ok(Value::Null),
            _ => Err(HostError::new(
                "unexpected_call",
                format!("{service}.{method}"),
            )),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted.lock().unwrap().push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn now_secs(&self) -> u64 {
        *self.now.lock().unwrap()
    }
}

pub(crate) fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub(crate) fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    let gate = Gate::default();
    run(api::dispatch(host, &gate, COMPUTE_HOSTS, method, input))
}

pub(crate) fn ok(host: &FakeHost, method: &str, input: Value) -> Value {
    call(host, method, input).expect("dispatch failed")
}

pub(crate) fn make_host(id: &str, cpu_milli: u32, memory_mb: u64, reachable: bool) -> ComputeHost {
    ComputeHost {
        id: id.to_owned(),
        label: id.to_owned(),
        cpu_milli_total: cpu_milli,
        cpu_milli_free: cpu_milli,
        memory_mb_total: memory_mb,
        memory_mb_free: memory_mb,
        agents_enabled: true,
        reachable,
    }
}

pub(crate) fn seed_host(host: &FakeHost, entry: ComputeHost) {
    let mut map: BTreeMap<String, ComputeHost> = host
        .get_kv(NAMESPACE, HOSTS_KEY)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    map.insert(entry.id.clone(), entry);
    host.put_kv(NAMESPACE, HOSTS_KEY, serde_json::to_value(map).unwrap());
}

#[test]
fn add_host_probes_lists_execs_and_removes() {
    let host = FakeHost::default();
    let added: ComputeHost = decode(ok(
        &host,
        "add_host",
        json!({ "id": "ovh", "label": "OVH", "ssh_target": "dyna@ovh" }),
    ))
    .unwrap();
    assert!(added.reachable);
    assert_eq!(added.cpu_milli_total, 4000);
    assert_eq!(added.memory_mb_total, 8192);
    assert!(added.agents_enabled);

    let exec_res: HostExecRes = decode(ok(
        &host,
        "exec",
        json!({ "host_id": "ovh", "argv": ["echo", "hi"] }),
    ))
    .unwrap();
    assert_eq!(exec_res.exit_code, 0);
    assert!(
        host.shell_commands()
            .iter()
            .any(|c| c.contains("ssh ") && c.contains("'dyna@ovh'"))
    );

    let _ = ok(&host, "remove_host", json!({ "id": "ovh" }));
    let list: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).unwrap();
    assert!(list.hosts.is_empty());
}

#[test]
fn mount_migrates_legacy_compute_host_ssh_state_idempotently() {
    let host = FakeHost::default();
    let mut legacy = BTreeMap::new();
    legacy.insert(
        "box1".to_owned(),
        SshHostConfig {
            id: "box1".to_owned(),
            label: "Box 1".to_owned(),
            ssh_target: "user@box1".to_owned(),
        },
    );
    host.put_kv(
        LEGACY_SSH_NAMESPACE,
        CONFIGS_KEY,
        serde_json::to_value(&legacy).unwrap(),
    );
    host.put_kv(LEGACY_SSH_NAMESPACE, LOCAL_ENABLED_KEY, json!(true));
    host.put_kv(
        NAMESPACE,
        AGENTS_OVERRIDES_KEY,
        json!({ "local": true, "box1": false }),
    );

    let gate = Gate::default();
    run(api::mount(&host, &gate)).unwrap();

    let migrated_configs: BTreeMap<String, SshHostConfig> =
        serde_json::from_value(host.get_kv(NAMESPACE, CONFIGS_KEY).unwrap()).unwrap();
    assert_eq!(migrated_configs, legacy);
    assert_eq!(host.get_kv(NAMESPACE, LOCAL_ENABLED_KEY), Some(json!(true)));

    let listed: ListComputeHostsRes = decode(ok(&host, "list", Value::Null)).unwrap();
    assert_eq!(listed.hosts.len(), 2);
    assert_eq!(listed.hosts[0].id, "local");
    assert!(listed.hosts[0].agents_enabled);
    assert_eq!(listed.hosts[1].id, "box1");
    assert!(!listed.hosts[1].agents_enabled);

    host.put_kv(LEGACY_SSH_NAMESPACE, CONFIGS_KEY, json!({}));
    run(api::mount(&host, &gate)).unwrap();
    let still_there: BTreeMap<String, SshHostConfig> =
        serde_json::from_value(host.get_kv(NAMESPACE, CONFIGS_KEY).unwrap()).unwrap();
    assert_eq!(still_there, legacy);
}

#[test]
fn reserve_renew_release_and_expiry_work() {
    let host = FakeHost::default();
    seed_host(&host, make_host("local", 4000, 8192, true));
    seed_host(&host, make_host("remote", 8000, 16384, true));

    let res: HostReservation = decode(ok(
        &host,
        "reserve",
        json!({ "reservation_id": "r1", "cpu_milli": 2000, "memory_mb": 4096, "ttl_secs": 60 }),
    ))
    .unwrap();
    assert_eq!(res.host_id, "local");
    assert_eq!(res.expires_at, 1_060);

    let renewed: HostReservation = decode(ok(
        &host,
        "renew",
        json!({ "reservation_id": "r1", "ttl_secs": 120 }),
    ))
    .unwrap();
    assert_eq!(renewed.expires_at, 1_120);

    host.set_now(1_200);
    let active: ListReservationsRes =
        decode(ok(&host, "list_reservations", Value::Null)).unwrap();
    assert!(active.reservations.is_empty());
}

#[test]
fn parse_probe_output_handles_linux_and_macos() {
    assert_eq!(
        shell::parse_probe_output("8\nMemTotal: 16777216 kB\nMemAvailable: 8388608 kB\n"),
        Some((8000, 16384, 8192))
    );
    assert_eq!(
        shell::parse_probe_output(
            "4\nMemBytes: 8589934592\nMach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free: 65536.\n"
        ),
        Some((4000, 8192, 1024))
    );
}

#[test]
fn ssh_command_enables_control_master_and_user_scoped_control_path() {
    let cmd = shell::ssh_command("ops@worker-1", &["podman".to_owned(), "ps".to_owned()]);
    assert!(
        cmd.starts_with("mkdir -p -m 700 \"${XDG_RUNTIME_DIR:-/tmp}/dyna-ssh-$(id -u)\" && ssh ")
    );
    assert!(cmd.contains("-o ControlMaster=auto"));
    assert!(cmd.contains("-o ControlPersist=60s"));
    assert!(cmd.contains("-o ControlPath=\"${XDG_RUNTIME_DIR:-/tmp}/dyna-ssh-$(id -u)/%C\""));
    assert!(cmd.contains("-o BatchMode=yes"));
    assert!(cmd.contains("'ops@worker-1' -- "));
}
