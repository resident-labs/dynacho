#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes};
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvEntry, KvGetReq, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{KernelError, Payload, PluginInstance};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::api;
use crate::forward::{self, ForwardSpec, PREPARE_SOCKET_SCRIPT, WAIT_SOCKET_SCRIPT};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{CONTAINER_SHARED_PATH, ID, SERVICE, SHARE_DOWN_EXIT, SHARE_UNMOUNTABLE_EXIT};
use crate::native::{DynaSharedFsNativePlugin, apply_mount_config, invoke};
use crate::scripts::{
    MOUNT_FOLDER_SCRIPT, PODMAN_SEES_SCRIPT, SHARE_NEEDS, mount_unit, server_unit, share_script,
    share_server_script, stop_server_command, unmount_script,
};
use crate::types::{
    AssignRes, HeartbeatHostRes, PathForRes, PodmanMountState, SharedFsConfig, StatusRes,
    UninstallRes, instance_id,
};

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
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
    unmount_exit: Mutex<i32>,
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
            (services::STORAGE, "kv_put") => self.kv_put(input),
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
        let value = guard.get(&(req.namespace, req.key)).cloned();
        Ok(json!({ "value": value }))
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input);
        self.store
            .lock()
            .unwrap()
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input);
        let guard = self.store.lock().unwrap();
        let entries = guard
            .iter()
            .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
            .map(|((_, key), value)| KvEntry {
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
        if cmd.contains("--unit=dynacho-share-server-") && cmd.contains("systemd-run") {
            *self.server_active.lock().unwrap() = true;
            return ok_shell("");
        }
        if cmd.starts_with("systemctl --user stop dynacho-share-server-") {
            *self.server_active.lock().unwrap() = false;
            return ok_shell("");
        }
        if cmd.starts_with("systemctl --user -q is-active dynacho-share-server-") {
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
        if cmd.starts_with("systemctl --user stop ") {
            self.forward_active
                .lock()
                .unwrap()
                .insert(host_id.to_owned(), false);
            self.remote_socket_present
                .lock()
                .unwrap()
                .insert(host_id.to_owned(), false);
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
        if tag == "dynacho-sharefs-unmount" {
            let code = *self.unmount_exit.lock().unwrap();
            if code == 0 {
                self.mount_up.lock().unwrap().insert(req.host_id.clone(), false);
                self.podman_sees
                    .lock()
                    .unwrap()
                    .insert(req.host_id.clone(), false);
            }
            return remote_exit(code, if code == 0 { "" } else { "remote unreachable" });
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
    let (_, host) = rest[..end].split_once('-')?;
    Some(host.to_owned())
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
    method: &str,
    input: Value,
) -> Result<Value, KernelError> {
    let payload = Payload::json(&input).unwrap();
    let res = invoke(host, method, payload).await?;
    Ok(res.parse_json().unwrap())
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
            crate::manifest::SSH_PROVIDER_SERVICE.to_owned(),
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
    let default_cfg = SharedFsConfig::default();
    let id = default_cfg.instance_id();
    assert_eq!(
        res.host_path,
        format!("/tmp/dynacho-sharefs-{id}/mount/proj-alpha/shared")
    );
    assert_eq!(res.container_path, CONTAINER_SHARED_PATH);
    assert_eq!(res.webdav_url, None);

    let local = host.local_calls.lock().unwrap();
    assert!(local.iter().any(|c| c.command.contains(&server_unit(&id))));
    assert!(local.iter().any(|c| {
        c.command.contains(&forward::unit_name(&id, "arch"))
            && c.command.contains("Restart=always")
            && c.command.contains("StreamLocalBindUnlink=yes")
    }));
    let remote = host.remote_calls.lock().unwrap();
    assert!(
        remote
            .iter()
            .any(|c| c.argv.iter().any(|a| a.contains(&mount_unit(&id))))
    );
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
    let script = share_script("abc123def456");
    assert!(script.contains("dynacho-sharefs-abc123def456.service"));
    assert!(script.contains("fusermount3 -uz"));
    assert!(
        share_server_script("abc123def456").contains("dynacho-share-server-abc123def456.service")
    );
    assert_eq!(
        forward::unit_name("abc123def456", "arch/box:1"),
        "dynacho-sharefs-fwd-abc123def456-arch-box-1.service"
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
async fn configure_and_assign_through_the_native_entry() {
    let host = FakeHost::default();
    let res: SharedFsConfig = decode(
        call_checked(&host, "configure", json!({ "server_socket": "/run/safe.sock" }))
            .await
            .unwrap(),
    );
    assert_eq!(res.server_socket, "/run/safe.sock");

    let assigned: AssignRes = decode(
        call_checked(
            &host,
            "assign",
            json!({ "session_id": "s1", "folder_id": "room-1" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(assigned.folder_id, "room-1");
}

#[tokio::test]
async fn path_for_heartbeat_and_status_through_the_native_entry() {
    let host = FakeHost::default();
    let path: PathForRes = decode(
        call_checked(
            &host,
            "path_for",
            json!({ "session_id": "s1", "host_id": "local" }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(path.container_path, CONTAINER_SHARED_PATH);

    let hb: HeartbeatHostRes = decode(
        call_checked(&host, "heartbeat_host", json!({ "host_id": "local" }))
            .await
            .unwrap(),
    );
    assert!(hb.healthy);

    let status: StatusRes = decode(call_checked(&host, "status", json!({})).await.unwrap());
    assert!(status.server_active);
}

#[tokio::test]
async fn forward_ensure_prepares_parent_dir_separates_target_and_polls_socket() {
    let host = FakeHost::with_remote("arch", "-oProxyCommand=bad");
    let spec = ForwardSpec {
        instance_id: "abc123def456",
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

#[tokio::test]
async fn customize_box_returns_mount_for_assigned_session_and_empty_otherwise() {
    let host = FakeHost::default();
    let unassigned = api::dispatch(
        &host,
        "customize_box",
        json!({ "session_id": "s_unassigned", "host_id": "local" }),
    )
    .await
    .unwrap();
    assert_eq!(unassigned, json!({}));

    let _ = api::dispatch(
        &host,
        "assign",
        json!({ "session_id": "s_room", "folder_id": "room-1" }),
    )
    .await
    .unwrap();
    let assigned = api::dispatch(
        &host,
        "customize_box",
        json!({ "session_id": "s_room", "host_id": "local" }),
    )
    .await
    .unwrap();
    assert_eq!(
        assigned,
        json!({
            "mounts": [{
                "host_path": "/var/lib/dynacho/sharedfs/room-1/shared",
                "container_path": CONTAINER_SHARED_PATH,
            }]
        })
    );
}

#[test]
fn different_server_roots_produce_disjoint_units_and_paths() {
    let cfg_a: SharedFsConfig =
        serde_json::from_value(json!({ "server_root": "/var/lib/dynacho/sharedfs" })).unwrap();
    let cfg_b: SharedFsConfig =
        serde_json::from_value(json!({ "server_root": "/tmp/dynacho-e2e-p2/sharedfs" })).unwrap();
    let (id_a, id_b) = (cfg_a.instance_id(), cfg_b.instance_id());
    assert_eq!(instance_id("/var/lib/dynacho/sharedfs/"), id_a);
    assert_ne!(id_a, id_b);
    assert_ne!(server_unit(&id_a), server_unit(&id_b));
    assert_ne!(mount_unit(&id_a), mount_unit(&id_b));
    assert_ne!(
        forward::unit_name(&id_a, "ovh-rise5"),
        forward::unit_name(&id_b, "ovh-rise5")
    );
    assert_ne!(cfg_a.server_socket, cfg_b.server_socket);
    assert_ne!(cfg_a.remote_mount_dir, cfg_b.remote_mount_dir);
    assert_ne!(cfg_a.remote_cache_dir, cfg_b.remote_cache_dir);
    assert_ne!(cfg_a.remote_socket, cfg_b.remote_socket);
    assert!(cfg_a.remote_mount_dir.starts_with(&format!("/tmp/dynacho-sharefs-{id_a}/")));
    assert!(cfg_b.remote_mount_dir.starts_with(&format!("/tmp/dynacho-sharefs-{id_b}/")));
}

#[tokio::test]
async fn different_server_roots_produce_disjoint_box_mounts() {
    let cfg_a: SharedFsConfig =
        serde_json::from_value(json!({ "server_root": "/var/lib/dynacho/sharedfs" })).unwrap();
    let cfg_b: SharedFsConfig =
        serde_json::from_value(json!({ "server_root": "/tmp/dynacho-e2e-p2/sharedfs" })).unwrap();
    let host_a = FakeHost::with_remote("ovh-rise5", "aria@ovh-rise5");
    let host_b = FakeHost::with_remote("ovh-rise5", "aria@ovh-rise5");
    for (host, cfg) in [(&host_a, &cfg_a), (&host_b, &cfg_b)] {
        let _ = api::dispatch(host, "configure", json!({ "server_root": cfg.server_root }))
            .await
            .unwrap();
        let _ = api::dispatch(
            host,
            "assign",
            json!({ "session_id": "s1", "folder_id": "room-1" }),
        )
        .await
        .unwrap();
    }
    let mount_a = api::dispatch(
        &host_a,
        "customize_box",
        json!({ "session_id": "s1", "host_id": "ovh-rise5" }),
    )
    .await
    .unwrap();
    let mount_b = api::dispatch(
        &host_b,
        "customize_box",
        json!({ "session_id": "s1", "host_id": "ovh-rise5" }),
    )
    .await
    .unwrap();
    assert_eq!(
        mount_a["mounts"][0]["host_path"],
        format!("{}/room-1/shared", cfg_a.remote_mount_dir)
    );
    assert_eq!(
        mount_b["mounts"][0]["host_path"],
        format!("{}/room-1/shared", cfg_b.remote_mount_dir)
    );
    assert_ne!(mount_a["mounts"][0]["host_path"], mount_b["mounts"][0]["host_path"]);
}

#[tokio::test]
async fn uninstall_stops_remote_mount_forward_and_server_for_instance() {
    let host = FakeHost::with_remote("ovh-rise5", "aria@ovh-rise5");
    let cfg: SharedFsConfig = decode(
        api::dispatch(
            &host,
            "configure",
            json!({ "server_root": "/tmp/dynacho-e2e-shared/sharedfs" }),
        )
        .await
        .unwrap(),
    );
    let id = cfg.instance_id();
    let _ = api::dispatch(
        &host,
        "path_for",
        json!({ "session_id": "s1", "host_id": "ovh-rise5" }),
    )
    .await
    .unwrap();
    host.local_calls.lock().unwrap().clear();
    host.remote_calls.lock().unwrap().clear();

    let res: UninstallRes = decode(call_checked(&host, "uninstall", json!({})).await.unwrap());
    assert_eq!(res.instance_id, id);
    assert!(res.server_stopped);
    assert_eq!(res.hosts_torn_down, vec!["ovh-rise5".to_owned()]);
    assert!(res.errors.is_empty());

    {
        let remote = host.remote_calls.lock().unwrap();
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].argv[2], unmount_script(&id));
        assert_eq!(remote[0].argv[4], cfg.remote_mount_dir);
        assert_eq!(remote[0].argv[5], cfg.remote_socket);

        let local = host.local_calls.lock().unwrap();
        assert!(local.iter().any(|c| c.command == forward::stop_command(&id, "ovh-rise5")));
        assert!(local.iter().any(|c| c.command == stop_server_command(&id, &cfg.server_socket)));
    }

    let status: StatusRes = decode(api::dispatch(&host, "status", json!({})).await.unwrap());
    assert!(!status.server_active);
    assert!(!status.hosts[0].forward_active);
    assert!(!status.hosts[0].mount_active);
}

#[tokio::test]
async fn uninstall_continues_local_teardown_on_remote_error_and_stays_instance_scoped() {
    let other_id = instance_id("/var/lib/dynacho/sharedfs");
    let host = FakeHost::with_remote("ovh-rise5", "aria@ovh-rise5");
    let cfg: SharedFsConfig = decode(
        api::dispatch(
            &host,
            "configure",
            json!({ "server_root": "/tmp/dynacho-e2e-task/sharedfs" }),
        )
        .await
        .unwrap(),
    );
    let id = cfg.instance_id();
    let _ = api::dispatch(
        &host,
        "path_for",
        json!({ "session_id": "s1", "host_id": "ovh-rise5" }),
    )
    .await
    .unwrap();
    host.local_calls.lock().unwrap().clear();
    *host.unmount_exit.lock().unwrap() = 255;

    let res: UninstallRes = decode(api::dispatch(&host, "uninstall", json!({})).await.unwrap());
    assert!(res.server_stopped);
    assert!(res.hosts_torn_down.is_empty());
    assert_eq!(res.errors.len(), 1);
    assert!(res.errors[0].contains("ovh-rise5"));

    let local = host.local_calls.lock().unwrap();
    assert!(local.iter().any(|c| c.command == forward::stop_command(&id, "ovh-rise5")));
    assert!(local.iter().any(|c| c.command == stop_server_command(&id, &cfg.server_socket)));
    assert!(!local.iter().any(|c| c.command.contains(&other_id)));
}
