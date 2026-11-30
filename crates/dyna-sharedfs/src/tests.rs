#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvEntry, KvGetReq, KvListReq, KvListRes,
};
use nacho_kernel::{KernelError, Payload, PluginInstance};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::api::{self, default_caller_policy};
use crate::forward::{self, ForwardSpec, PREPARE_SOCKET_SCRIPT, WAIT_SOCKET_SCRIPT};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{CONTAINER_SHARED_PATH, ID, SERVICE, SHARE_DOWN_EXIT, SHARE_UNMOUNTABLE_EXIT};
use crate::native::{DynaSharedFsNativePlugin, apply_mount_config, invoke_with_policy};
use crate::scripts::{MOUNT_FOLDER_SCRIPT, PODMAN_SEES_SCRIPT, SHARE_NEEDS, share_script, share_server_script};
use crate::types::{
    AssignRes, HeartbeatHostRes, PathForRes, PodmanMountState, SharedFsConfig, StatusRes,
};

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    ssh_targets: Mutex<BTreeMap<String, String>>,
    local_calls: Mutex<Vec<ShellRunReq>>,
    remote_calls: Mutex<Vec<HostExecReq>>,
    server_active: Mutex<bool>,
    forward_active: Mutex<BTreeMap<String, bool>>,
    remote_socket_present: Mutex<BTreeMap<String, bool>>,
    mount_up: Mutex<BTreeMap<String, bool>>,
    podman_sees: Mutex<BTreeMap<String, bool>>,
    share_script_exit: Mutex<i32>,
    mount_folder_exit: Mutex<i32>,
}

impl FakeHost {
    fn with_remote(host_id: &str, ssh_target: &str) -> Self {
        let host = Self::default();
        host.ssh_targets
            .lock()
            .unwrap()
            .insert(host_id.to_owned(), ssh_target.to_owned());
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::SHELL_LOCAL, "run") => self.shell_run(input),
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec") => self.remote_exec(input),
            ("service.compute_host.ssh", "get_target") => self.get_target(input),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input);
        let guard = self.store.lock().unwrap();
        let (value, version) = guard
            .get(&(req.namespace, req.key))
            .cloned()
            .map_or((None, 0), |(v, ver)| (Some(v), ver));
        Ok(json!({ "value": value, "version": version }))
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input);
        let mut guard = self.store.lock().unwrap();
        let conflicts = find_conflicts(&guard, &req.ops);
        if !conflicts.is_empty() {
            let res = KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts,
            };
            return Ok(serde_json::to_value(res).unwrap());
        }
        let versions = apply_ops(&mut guard, req.ops);
        let res = KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        };
        Ok(serde_json::to_value(res).unwrap())
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input);
        let guard = self.store.lock().unwrap();
        let entries = guard
            .iter()
            .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
            .map(|((_, key), (value, _))| KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        Ok(serde_json::to_value(KvListRes { entries }).unwrap())
    }

    fn get_target(&self, input: Value) -> Result<Value, HostError> {
        let host_id = input
            .get("host_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target = self.ssh_targets.lock().unwrap().get(host_id).cloned();
        Ok(json!({ "ssh_target": target }))
    }

    fn shell_run(&self, input: Value) -> Result<Value, HostError> {
        let req: ShellRunReq = decode(input);
        self.local_calls.lock().unwrap().push(req.clone());
        let cmd = &req.command;
        if cmd.contains("dynacho-share-server.service") && cmd.contains("systemd-run") {
            *self.server_active.lock().unwrap() = true;
            return ok_shell("");
        }
        if cmd == "systemctl --user -q is-active dynacho-share-server.service" {
            let active = *self.server_active.lock().unwrap();
            return shell_exit(if active { 0 } else { 3 }, "");
        }
        if let Some(host_id) = extract_fwd_host(cmd) {
            return self.handle_forward_local(cmd, &host_id);
        }
        ok_shell("")
    }

    fn handle_forward_local(&self, cmd: &str, host_id: &str) -> Result<Value, HostError> {
        if cmd.contains("systemd-run") {
            self.forward_active
                .lock()
                .unwrap()
                .insert(host_id.to_owned(), true);
            self.remote_socket_present
                .lock()
                .unwrap()
                .insert(host_id.to_owned(), true);
            return ok_shell("");
        }
        let active = self
            .forward_active
            .lock()
            .unwrap()
            .get(host_id)
            .copied()
            .unwrap_or(false);
        shell_exit(if active { 0 } else { 3 }, "")
    }

    fn remote_exec(&self, input: Value) -> Result<Value, HostError> {
        let req: HostExecReq = decode(input);
        self.remote_calls.lock().unwrap().push(req.clone());
        if req.argv.first().map(String::as_str) == Some("test") {
            let present = self.flag(&self.remote_socket_present, &req.host_id);
            return remote_exit(if present { 0 } else { 1 }, "");
        }
        self.handle_remote_bash(&req)
    }

    fn handle_remote_bash(&self, req: &HostExecReq) -> Result<Value, HostError> {
        let tag = req.argv.get(3).map(String::as_str).unwrap_or_default();
        let script = req.argv.get(2).map(String::as_str).unwrap_or_default();
        if script == PREPARE_SOCKET_SCRIPT {
            self.remote_socket_present
                .lock()
                .unwrap()
                .insert(req.host_id.clone(), false);
            return remote_exit(0, "");
        }
        if script == WAIT_SOCKET_SCRIPT {
            let present = self.flag(&self.remote_socket_present, &req.host_id);
            return remote_exit(if present { 0 } else { 1 }, "");
        }
        if tag == "dynacho-sharefs-check" {
            return self.handle_remote_check(&req.host_id);
        }
        if tag == "dynacho-sharefs-podman" {
            let sees = self.flag(&self.podman_sees, &req.host_id);
            return remote_exit(if sees { 0 } else { 1 }, "podman namespace stale");
        }
        if script.contains("exit 253") {
            let code = *self.mount_folder_exit.lock().unwrap();
            return remote_exit(code, if code == 0 { "" } else { "mount down" });
        }
        let code = *self.share_script_exit.lock().unwrap();
        if code == 0 {
            self.mount_up.lock().unwrap().insert(req.host_id.clone(), true);
            self.podman_sees.lock().unwrap().insert(req.host_id.clone(), true);
        }
        remote_exit(code, if code == 0 { "" } else { "share failed" })
    }

    fn handle_remote_check(&self, host_id: &str) -> Result<Value, HostError> {
        if !self.flag(&self.remote_socket_present, host_id) {
            return remote_exit(11, "remote socket missing");
        }
        if !self.flag(&self.mount_up, host_id) {
            return remote_exit(12, "mount is down");
        }
        remote_exit(0, "")
    }

    fn flag(&self, map: &Mutex<BTreeMap<String, bool>>, host_id: &str) -> bool {
        map.lock().unwrap().get(host_id).copied().unwrap_or(false)
    }
}

fn find_conflicts(
    store: &BTreeMap<(String, String), (Value, u64)>,
    ops: &[KvBatchOp],
) -> Vec<KvConflict> {
    let mut conflicts = Vec::new();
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
            } => (namespace, key, expected_version),
        };
        let actual = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
        if let Some(exp) = expected
            && *exp != actual
        {
            conflicts.push(KvConflict {
                namespace: ns.clone(),
                key: key.clone(),
                expected_version: *exp,
                actual_version: actual,
            });
        }
    }
    conflicts
}

fn apply_ops(
    store: &mut BTreeMap<(String, String), (Value, u64)>,
    ops: Vec<KvBatchOp>,
) -> Vec<u64> {
    let mut versions = Vec::new();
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
}

fn extract_fwd_host(cmd: &str) -> Option<String> {
    let idx = cmd.find("dynacho-sharefs-fwd-")?;
    let rest = &cmd[idx + "dynacho-sharefs-fwd-".len()..];
    let end = rest.find(".service")?;
    Some(rest[..end].to_owned())
}

fn ok_shell(stdout: &str) -> Result<Value, HostError> {
    shell_exit(0, stdout)
}

fn shell_exit(exit_code: i32, stderr: &str) -> Result<Value, HostError> {
    Ok(serde_json::to_value(ShellRunRes {
        stdout: String::new(),
        stderr: stderr.to_owned(),
        exit_code,
    })
    .unwrap())
}

fn remote_exit(exit_code: i32, stderr: &str) -> Result<Value, HostError> {
    Ok(serde_json::to_value(HostExecRes {
        stdout: String::new(),
        stderr: stderr.to_owned(),
        exit_code,
    })
    .unwrap())
}

fn decode<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

async fn call_checked(
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, KernelError> {
    let payload = Payload::json(&input).unwrap();
    let res = invoke_with_policy(host, &default_caller_policy(), caller, method, payload).await?;
    Ok(res.parse_json().unwrap())
}

fn assert_forbidden(err: KernelError) {
    assert!(
        matches!(err, KernelError::Plugin { ref code, .. } if code == "forbidden"),
        "expected forbidden error, got {err:?}"
    );
}

#[test]
fn native_manifest_matches_contract() {
    let plugin = DynaSharedFsNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.provides, vec![SERVICE.to_owned()]);
    assert_eq!(
        manifest.requires,
        vec![
            services::STORAGE.to_owned(),
            dyna_compute_hosts_contracts::COMPUTE_HOSTS.to_owned(),
            services::SHELL_LOCAL.to_owned(),
        ]
    );
}

#[tokio::test]
async fn assign_persists_mapping_and_rejects_invalid_folder_id() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    let assigned: AssignRes = decode(
        api::dispatch(
            &host,
            "assign",
            json!({ "session_id": "s1", "folder_id": "proj-alpha" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(assigned.session_id, "s1");
    assert_eq!(assigned.folder_id, "proj-alpha");

    for bad in ["", ".", "..", "a/b", "a\\b", "has space"] {
        let err = api::dispatch(
            &host,
            "assign",
            json!({ "session_id": "s1", "folder_id": bad }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_folder_id");
    }
}

#[tokio::test]
async fn path_for_remote_ensures_server_forward_mount_and_folder() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    let _ = api::dispatch(
        &host,
        "assign",
        json!({ "session_id": "s1", "folder_id": "proj-alpha" }),
    )
    .await
    .unwrap();

    let res: PathForRes = decode(
        api::dispatch(
            &host,
            "path_for",
            json!({ "session_id": "s1", "host_id": "arch" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(res.host_path, "/tmp/dynacho-sharefs/mount/proj-alpha/shared");
    assert_eq!(res.container_path, CONTAINER_SHARED_PATH);
    assert_eq!(res.webdav_url, None);

    let local = host.local_calls.lock().unwrap();
    assert!(local.iter().any(|c| c.command.contains("dynacho-share-server.service")));
    assert!(local.iter().any(|c| {
        c.command.contains("dynacho-sharefs-fwd-arch.service")
            && c.command.contains("Restart=always")
            && c.command.contains("StreamLocalBindUnlink=yes")
    }));
    let remote = host.remote_calls.lock().unwrap();
    assert!(remote.iter().any(|c| c.argv.iter().any(|a| a.contains("dynacho-sharefs.service"))));
    assert!(remote.iter().any(|c| c.argv.iter().any(|a| a.contains("exit 253"))));
}

#[tokio::test]
async fn path_for_local_skips_ssh_forward_and_creates_local_dir() {
    let host = FakeHost::default();
    let res: PathForRes = decode(
        api::dispatch(
            &host,
            "path_for",
            json!({ "session_id": "thread-42", "host_id": "local" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(res.host_path, "/var/lib/dynacho/sharedfs/thread-42/shared");
    assert_eq!(res.container_path, CONTAINER_SHARED_PATH);
    assert!(host.remote_calls.lock().unwrap().is_empty());
    assert!(
        host.local_calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.command.contains("mkdir -p -m 0700"))
    );
}

#[tokio::test]
async fn path_for_refuses_when_mount_folder_exits_253() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    *host.mount_folder_exit.lock().unwrap() = SHARE_DOWN_EXIT;

    let err = api::dispatch(
        &host,
        "path_for",
        json!({ "session_id": "s2", "host_id": "arch" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "share_down");

    let status: StatusRes = decode(api::dispatch(&host, "status", json!({})).await.unwrap());
    assert_eq!(status.hosts.len(), 1);
    assert!(!status.hosts[0].mount_active);
    assert_eq!(status.hosts[0].podman_state, PodmanMountState::Unverified);
}

#[tokio::test]
async fn path_for_reports_permanent_unmountable_on_exit_2() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    *host.share_script_exit.lock().unwrap() = SHARE_UNMOUNTABLE_EXIT;

    let err = api::dispatch(
        &host,
        "path_for",
        json!({ "session_id": "s3", "host_id": "arch" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "share_unmountable");
}

#[tokio::test]
async fn heartbeat_host_repairs_dead_forward_and_mount() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    let repaired: HeartbeatHostRes = decode(
        api::dispatch(&host, "heartbeat_host", json!({ "host_id": "arch" }))
            .await
            .unwrap(),
    );
    assert!(repaired.healthy);
    assert!(repaired.repaired);

    let steady: HeartbeatHostRes = decode(
        api::dispatch(&host, "heartbeat_host", json!({ "host_id": "arch" }))
            .await
            .unwrap(),
    );
    assert!(steady.healthy);
    assert!(!steady.repaired);
}

#[tokio::test]
async fn status_reports_server_and_tracked_hosts() {
    let host = FakeHost::with_remote("arch", "aria@arch");
    let _ = api::dispatch(
        &host,
        "path_for",
        json!({ "session_id": "s1", "host_id": "arch" }),
    )
    .await
    .unwrap();
    host.remote_calls.lock().unwrap().clear();

    let status: StatusRes = decode(api::dispatch(&host, "status", json!({})).await.unwrap());
    assert!(status.server_active);
    assert_eq!(status.hosts.len(), 1);
    assert_eq!(status.hosts[0].host_id, "arch");
    assert!(status.hosts[0].forward_active);
    assert!(status.hosts[0].mount_active);
    assert_eq!(status.hosts[0].podman_state, PodmanMountState::Verified);
    assert!(host.remote_calls.lock().unwrap().is_empty());
}

#[test]
fn scripts_contain_expected_guards_and_units() {
    assert!(SHARE_NEEDS.contains("/dev/fuse"));
    assert!(SHARE_NEEDS.contains("exit 2"));
    assert!(SHARE_NEEDS.contains("user_allow_other"));
    assert!(PODMAN_SEES_SCRIPT.starts_with("command -v podman >/dev/null || exit 0"));
    assert!(PODMAN_SEES_SCRIPT.contains("podman-namespace.lock"));
    assert!(PODMAN_SEES_SCRIPT.contains("podman system migrate"));
    assert!(MOUNT_FOLDER_SCRIPT.contains("exit 253"));
    let script = share_script();
    assert!(script.contains("dynacho-sharefs.service"));
    assert!(script.contains("fusermount3 -uz"));
    assert!(share_server_script().contains("dynacho-share-server.service"));
    assert_eq!(
        forward::unit_name("arch/box:1"),
        "dynacho-sharefs-fwd-arch-box-1.service"
    );
}

#[tokio::test]
async fn mount_config_empty_object_and_null_preserve_stored_config() {
    let host = FakeHost::default();
    let configured: SharedFsConfig = decode(
        api::dispatch(
            &host,
            "configure",
            json!({ "server_socket": "/run/custom-share.sock" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(configured.server_socket, "/run/custom-share.sock");

    apply_mount_config(&host, &Payload::json(&json!({})).unwrap())
        .await
        .unwrap();
    apply_mount_config(&host, &Payload::json(&Value::Null).unwrap())
        .await
        .unwrap();

    let status: StatusRes = decode(api::dispatch(&host, "status", json!({})).await.unwrap());
    assert_eq!(status.server_socket, "/run/custom-share.sock");

    apply_mount_config(
        &host,
        &Payload::json(&json!({ "server_socket": "/run/updated-share.sock" })).unwrap(),
    )
    .await
    .unwrap();
    let updated: StatusRes = decode(api::dispatch(&host, "status", json!({})).await.unwrap());
    assert_eq!(updated.server_socket, "/run/updated-share.sock");
}

#[tokio::test]
async fn configure_rejects_empty_paths_and_colons_in_sockets() {
    let host = FakeHost::default();
    for bad in [
        json!({ "server_socket": "" }),
        json!({ "remote_socket": "   " }),
        json!({ "server_socket": "/tmp/a:b.sock" }),
        json!({ "remote_socket": "/tmp/c:d.sock" }),
        json!({ "server_root": "" }),
    ] {
        let err = api::dispatch(&host, "configure", bad).await.unwrap_err();
        assert_eq!(err.code, "invalid_argument");
    }
}

#[tokio::test]
async fn caller_policy_rejects_missing_untrusted_and_prefix_callers() {
    let host = FakeHost::default();
    let methods = [
        ("configure", json!({ "server_socket": "/run/safe.sock" })),
        ("assign", json!({ "session_id": "s1", "folder_id": "room-1" })),
        ("path_for", json!({ "session_id": "s1", "host_id": "local" })),
        ("heartbeat_host", json!({ "host_id": "local" })),
        ("status", json!({})),
    ];

    for (method, body) in &methods {
        for missing in [None, Some("")] {
            let err = call_checked(&host, missing, method, body.clone())
                .await
                .unwrap_err();
            assert_forbidden(err);
        }
    }

    for untrusted in [
        "untrusted.plugin",
        "dyna.agy",
        "nacho.ui-evil",
        "nacho.ui-web",
        "dyna.rooms.evil",
        "dyna.runtime-podman-evil",
    ] {
        for (method, body) in &methods[..4] {
            let err = call_checked(&host, Some(untrusted), method, body.clone())
                .await
                .unwrap_err();
            assert_forbidden(err);
        }
    }

    for non_rooms in [
        "dyna.owner",
        "dyna.ui",
        "nacho.ui.conversation",
        "nacho.ui.shell",
        "dyna.runtime-podman",
    ] {
        let err = call_checked(&host, Some(non_rooms), "assign", methods[1].1.clone())
            .await
            .unwrap_err();
        assert_forbidden(err);
    }
}

#[tokio::test]
async fn caller_policy_allows_configure_and_assign_callers() {
    let host = FakeHost::default();
    let cfg_body = json!({ "server_socket": "/run/safe.sock" });
    for trusted in [
        "dyna.owner",
        "dyna.ui",
        "dyna.rooms",
        "nacho.ui.conversation",
        "nacho.ui.shell",
    ] {
        let res: SharedFsConfig = decode(
            call_checked(&host, Some(trusted), "configure", cfg_body.clone())
                .await
                .unwrap(),
        );
        assert_eq!(res.server_socket, "/run/safe.sock");
    }

    let assigned: AssignRes = decode(
        call_checked(
            &host,
            Some("dyna.rooms"),
            "assign",
            json!({ "session_id": "s1", "folder_id": "room-1" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(assigned.folder_id, "room-1");
}

#[tokio::test]
async fn caller_policy_allows_runtime_and_status_callers() {
    let host = FakeHost::default();
    for runtime in [
        "dyna.runtime-podman",
        "nacho.runtime.local",
        "dyna.rooms",
        "dyna.owner",
        "dyna.ci",
        "dyna.images",
    ] {
        let path: PathForRes = decode(
            call_checked(
                &host,
                Some(runtime),
                "path_for",
                json!({ "session_id": "s1", "host_id": "local" }),
            )
            .await
            .unwrap(),
        );
        assert_eq!(path.container_path, CONTAINER_SHARED_PATH);

        let hb: HeartbeatHostRes = decode(
            call_checked(
                &host,
                Some(runtime),
                "heartbeat_host",
                json!({ "host_id": "local" }),
            )
            .await
            .unwrap(),
        );
        assert!(hb.healthy);
    }

    let status: StatusRes = decode(
        call_checked(&host, Some("dyna.ui"), "status", json!({}))
            .await
            .unwrap(),
    );
    assert!(status.server_active);
}

#[tokio::test]
async fn forward_ensure_prepares_parent_dir_separates_target_and_polls_socket() {
    let host = FakeHost::with_remote("arch", "-oProxyCommand=bad");
    let spec = ForwardSpec {
        host_id: "arch",
        ssh_target: "-oProxyCommand=bad",
        local_socket: "/tmp/local.sock",
        remote_socket: "/tmp/cold-dir/server.sock",
    };
    let restarted = forward::ensure(&host, &spec).await.unwrap();
    assert!(restarted);

    let local = host.local_calls.lock().unwrap();
    assert!(local.iter().any(|c| {
        c.command
            .contains("-R '/tmp/cold-dir/server.sock:/tmp/local.sock' -- '-oProxyCommand=bad'")
    }));

    let remote = host.remote_calls.lock().unwrap();
    assert_eq!(remote.len(), 2);
    assert_eq!(remote[0].argv[2], PREPARE_SOCKET_SCRIPT);
    assert_eq!(remote[0].argv[4], "/tmp/cold-dir/server.sock");
    assert_eq!(remote[1].argv[2], WAIT_SOCKET_SCRIPT);
    assert_eq!(remote[1].argv[4], "/tmp/cold-dir/server.sock");
}
