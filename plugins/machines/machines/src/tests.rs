#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_machines_contracts::{
    EnrollMachineReq, EnrollMachineRes, ExecShellReq, ExecShellRes, ExecStatus, ExpectedPeer,
    GetMachineReq, GetMachineRes, ListMachinesRes, MACHINES_SERVICE, METHOD_ENROLL,
    METHOD_EXEC_SHELL, METHOD_GET, METHOD_LIST, METHOD_PROBE, METHOD_REMOVE, METHOD_SET_STATE,
    MachineState, ProbeMachineReq, ProbeMachineRes, RemoveMachineReq, SetMachineStateReq,
    SshProfile,
};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSurface};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::probe_parse::parse_probe_output;
use crate::settings::{
    ACTION_ENROLL_OPEN, ACTION_ENROLL_SUBMIT, ACTION_PROBE, ACTION_REMOVE, ACTION_REMOVE_ASK,
    ACTION_SET_STATE, SLOT_SETTINGS, field_id,
};
use crate::ssh::{
    SshBinaries, build_probe_args, build_remote_command, posix_single_quote,
    validate_known_hosts_option_path,
};
use crate::validate::{host_key_fingerprint, validate_enrollment};
use crate::{DynaMachinesNativePlugin, SERVICE};

const SAMPLE_KEY_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";
const SAMPLE_KEY_B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIi";

struct PauseGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Default)]
struct MemoryStorage {
    data: Mutex<BTreeMap<(String, String), Value>>,
    pause_get: Mutex<Option<Arc<PauseGate>>>,
}

impl MemoryStorage {
    fn arm_pause_get(&self) -> Arc<PauseGate> {
        let gate = Arc::new(PauseGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *self.pause_get.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }
}

impl PluginInstance for MemoryStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.storage".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service("service.storage")?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "kv_get" {
                let gate = self.pause_get.lock().unwrap().take();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            let mut map = self.data.lock().unwrap();
            match method {
                "kv_get" => {
                    let req: KvGetReq = input.parse_json()?;
                    let value = map.get(&(req.namespace, req.key)).cloned();
                    Payload::json(&KvGetRes { value })
                }
                "kv_put" => {
                    let req: KvPutReq = input.parse_json()?;
                    map.insert((req.namespace, req.key), req.value);
                    Payload::json(&json!({ "ok": true }))
                }
                "kv_delete" => {
                    let req: KvDeleteReq = input.parse_json()?;
                    map.remove(&(req.namespace, req.key));
                    Payload::json(&json!({ "ok": true }))
                }
                "kv_list" => {
                    let req: KvListReq = input.parse_json()?;
                    let entries = map
                        .iter()
                        .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                        .map(|((_, k), v)| KvEntry {
                            key: k.clone(),
                            value: v.clone(),
                        })
                        .collect();
                    Payload::json(&KvListRes { entries })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

fn sample_ssh() -> SshProfile {
    SshProfile {
        destination: "100.64.0.10".to_owned(),
        port: 22,
        user: "dyna".to_owned(),
        identity_file: "/etc/dynacho/keys/id_ed25519".to_owned(),
        host_key: SAMPLE_KEY_A.to_owned(),
    }
}

fn sample_enroll_req() -> EnrollMachineReq {
    EnrollMachineReq {
        slug: "ovh-rise5".to_owned(),
        label: "OVH Rise 5".to_owned(),
        state: None,
        exec_ssh: sample_ssh(),
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path.to_string_lossy().into_owned()
}

async fn mount_test_kernel(binaries: SshBinaries) -> Arc<Kernel> {
    let kernel = Arc::new(Kernel::new());
    kernel
        .register_plugin(Arc::new(MemoryStorage::default()), Payload::empty())
        .await
        .unwrap();
    let plugin = DynaMachinesNativePlugin::with_ssh_binaries(binaries);
    kernel
        .register_plugin(Arc::new(plugin), Payload::empty())
        .await
        .unwrap();
    kernel
}

async fn call_machines<Req: serde::Serialize, Res: serde::de::DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    req: &Req,
) -> Res {
    kernel
        .call_service(MACHINES_SERVICE, method, Payload::json(req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn set_machine_state(kernel: &Kernel, id: &str, state: MachineState) {
    let _: Value = call_machines(
        kernel,
        METHOD_SET_STATE,
        &SetMachineStateReq {
            enrollment_id: id.to_owned(),
            state,
        },
    )
    .await;
}

#[test]
fn probe_parser_handles_linux_and_macos_outputs() {
    let linux = parse_probe_output(
        "os=Linux\narch=x86_64\ncpu=16\nmem_kb_total=65536000\nmem_kb_free=40960000\n",
        100,
    );
    assert!(linux.reachable);
    assert_eq!(linux.os, "linux");
    assert_eq!(linux.arch, "x86_64");
    assert_eq!(linux.cpu_count, Some(16));
    assert_eq!(linux.memory_mb_total, Some(64_000));
    assert_eq!(linux.memory_mb_free, Some(40_000));

    let macos = parse_probe_output(
        "os=Darwin\narch=arm64\ncpu=10\nmem_bytes=34359738368\n",
        200,
    );
    assert!(macos.reachable);
    assert_eq!(macos.os, "macos");
    assert_eq!(macos.arch, "aarch64");
    assert_eq!(macos.cpu_count, Some(10));
    assert_eq!(macos.memory_mb_total, Some(32_768));
    assert_eq!(macos.memory_mb_free, None);
}

#[test]
fn probe_parser_handles_partial_and_zero_outputs() {
    let zeros = parse_probe_output(
        "banner line\nos=\narch=???\ncpu=0\nmem_kb_total=0\nmem_kb_free=512\n",
        300,
    );
    assert_eq!(zeros.os, "unknown");
    assert_eq!(zeros.arch, "unknown");
    assert_eq!(zeros.cpu_count, None);
    assert_eq!(zeros.memory_mb_total, None);
    assert_eq!(zeros.memory_mb_free, None);
}

#[test]
fn enrollment_validation_enforces_all_field_rules() {
    let mut valid = sample_enroll_req();
    valid.slug = "  ovh-rise_5  ".to_owned();
    valid.label = "  OVH Rise 5  ".to_owned();
    valid.exec_ssh.host_key = format!("  {SAMPLE_KEY_A} root@host  ");
    let parsed = validate_enrollment(valid).unwrap();
    assert_eq!(parsed.slug, "ovh-rise_5");
    assert_eq!(parsed.label, "OVH Rise 5");
    assert_eq!(parsed.state, MachineState::Active);
    assert_eq!(parsed.exec_ssh.host_key, SAMPLE_KEY_A);
    assert!(host_key_fingerprint(&parsed.exec_ssh.host_key).starts_with("SHA256:"));

    let bad_cases: [fn(&mut EnrollMachineReq); 14] = [
        |r| r.slug = String::new(),
        |r| r.slug = "Upper".to_owned(),
        |r| r.slug = "bad slug".to_owned(),
        |r| r.label = "bad\nlabel".to_owned(),
        |r| r.exec_ssh.destination = "-oProxyCommand=bad".to_owned(),
        |r| r.exec_ssh.destination = "host name".to_owned(),
        |r| r.exec_ssh.port = 0,
        |r| r.exec_ssh.user = "-root".to_owned(),
        |r| r.exec_ssh.identity_file = "relative/key".to_owned(),
        |r| r.exec_ssh.host_key = String::new(),
        |r| r.exec_ssh.host_key = "ssh-ed25519".to_owned(),
        |r| r.exec_ssh.host_key = "BADTYPE AAAA".to_owned(),
        |r| r.exec_ssh.host_key = "ssh-ed25519 not-valid-base64!!!".to_owned(),
        |r| r.exec_ssh.host_key = format!("{SAMPLE_KEY_A}\nextra line"),
    ];
    for mutate in bad_cases {
        let mut req = sample_enroll_req();
        mutate(&mut req);
        assert!(validate_enrollment(req).is_err());
    }
}

#[test]
fn ssh_probe_args_pin_all_security_options() {
    let profile = sample_ssh();
    let pinned_path = PathBuf::from("/tmp/dm-kh-test");
    let args = build_probe_args(&profile, &pinned_path);
    for required in [
        "BatchMode=yes".to_owned(),
        "ConnectTimeout=10".to_owned(),
        "StrictHostKeyChecking=yes".to_owned(),
        format!("UserKnownHostsFile={}", pinned_path.display()),
        "GlobalKnownHostsFile=/dev/null".to_owned(),
        "VerifyHostKeyDNS=no".to_owned(),
        "IdentitiesOnly=yes".to_owned(),
        "ForwardAgent=no".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
    ] {
        assert!(args.contains(&required), "missing arg {required}");
    }
    for pair in [
        ["-F", "/dev/null"],
        ["-i", profile.identity_file.as_str()],
        ["-p", "22"],
        ["--", "dyna@100.64.0.10"],
    ] {
        assert!(args.windows(2).any(|w| w == pair), "missing pair {pair:?}");
    }
    for forbidden in ["-R", "-L", "-D", "-A", "ControlMaster=auto", "ControlPersist=60s"] {
        assert!(!args.contains(&forbidden.to_owned()), "forbidden flag {forbidden}");
    }
}

#[test]
fn known_hosts_option_path_rejects_unsafe_openssh_characters() {
    assert!(validate_known_hosts_option_path(Path::new("/tmp/dm-kh-abc123")).is_ok());
    for bad in [
        "/tmp/dir with space/kh",
        "/tmp/dm-%h/kh",
        "/tmp/dm-\"quote\"/kh",
        "/tmp/dm-\\slash/kh",
        "/tmp/dm-ctrl\n/kh",
        "",
    ] {
        assert!(
            validate_known_hosts_option_path(Path::new(bad)).is_err(),
            "unsafe path must be rejected: {bad:?}"
        );
    }
}

#[tokio::test]
async fn probe_writes_only_enrolled_host_key_and_fake_peer_rejects_other_key() {
    let dir = tempfile::tempdir().unwrap();
    let captured_args = dir.path().join("args.txt");
    let captured_kh = dir.path().join("kh.txt");
    let offered_key = dir.path().join("offered_key.txt");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nkh=''\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    UserKnownHostsFile=*) kh=\"${{arg#UserKnownHostsFile=}}\" ;;\n  esac\ndone\ncp \"$kh\" \"{}\"\noffered=$(cat \"{}\")\nif grep -Fqx \"[100.64.0.10]:2222 $offered\" \"$kh\"; then\n  printf 'os=Linux\\narch=x86_64\\ncpu=4\\nmem_kb_total=8192000\\n'\n  exit 0\nfi\necho 'Host key verification failed.' >&2\nexit 255\n",
            captured_args.display(),
            captured_kh.display(),
            offered_key.display()
        ),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;

    let mut req = sample_enroll_req();
    req.exec_ssh.port = 2222;
    req.exec_ssh.host_key = SAMPLE_KEY_A.to_owned();
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &req).await;
    let id = enrolled.record.enrollment_id;

    fs::write(&offered_key, SAMPLE_KEY_A).unwrap();
    let ok_probe: ProbeMachineRes =
        call_machines(&kernel, METHOD_PROBE, &ProbeMachineReq { enrollment_id: id.clone() }).await;
    assert!(ok_probe.probe.reachable);

    let args_text = fs::read_to_string(&captured_args).unwrap();
    assert!(args_text.contains("GlobalKnownHostsFile=/dev/null"));
    assert!(args_text.contains("StrictHostKeyChecking=yes"));
    assert!(args_text.contains("VerifyHostKeyDNS=no"));
    let kh_text = fs::read_to_string(&captured_kh).unwrap();
    assert_eq!(kh_text, format!("[100.64.0.10]:2222 {SAMPLE_KEY_A}\n"));
    assert!(!kh_text.contains(SAMPLE_KEY_B));

    fs::write(&offered_key, SAMPLE_KEY_B).unwrap();
    let bad_probe: ProbeMachineRes =
        call_machines(&kernel, METHOD_PROBE, &ProbeMachineReq { enrollment_id: id }).await;
    assert!(!bad_probe.probe.reachable);
    assert_eq!(
        bad_probe.probe.detail.as_deref(),
        Some("Host key does not match the enrolled key")
    );
}

#[tokio::test]
async fn probe_formats_openssh_host_key_mismatch_and_multiline_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-mismatch",
        "#!/bin/sh\nprintf '@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\\n@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\\nHost key verification failed.\\n' >&2\nexit 255\n",
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let probed: ProbeMachineRes = call_machines(
        &kernel,
        METHOD_PROBE,
        &ProbeMachineReq {
            enrollment_id: enrolled.record.enrollment_id,
        },
    )
    .await;
    assert!(!probed.probe.reachable);
    assert_eq!(
        probed.probe.detail.as_deref(),
        Some("Host key does not match the enrolled key")
    );

    let long_reason = "Permission denied (publickey) ".repeat(12);
    let fake_ssh2 = write_script(
        dir.path(),
        "fake-ssh-multiline",
        &format!(
            "#!/bin/sh\nprintf 'Warning: banner line\\nsecond line\\n{}\\n\\n' >&2\nexit 255\n",
            long_reason.trim()
        ),
    );
    let kernel2 = mount_test_kernel(SshBinaries { ssh: fake_ssh2 }).await;
    let enrolled2: EnrollMachineRes = call_machines(&kernel2, METHOD_ENROLL, &sample_enroll_req()).await;
    let probed2: ProbeMachineRes = call_machines(
        &kernel2,
        METHOD_PROBE,
        &ProbeMachineReq {
            enrollment_id: enrolled2.record.enrollment_id,
        },
    )
    .await;
    assert!(!probed2.probe.reachable);
    let detail = probed2.probe.detail.as_deref().unwrap();
    assert!(detail.contains("Permission denied (publickey)"), "unexpected detail: {detail}");
    assert!(!detail.contains("Warning: banner line"), "must use last non-empty line: {detail}");
    assert!(detail.chars().count() <= 200, "detail must be capped: {}", detail.chars().count());
}

#[tokio::test]
async fn enroll_probe_and_state_lifecycle_with_fake_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let ssh_log = dir.path().join("ssh.log");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nprintf 'os=Linux\\narch=x86_64\\ncpu=8\\nmem_kb_total=16384000\\nmem_kb_free=8192000\\n'\n",
            ssh_log.display()
        ),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;

    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    assert!(enrolled.record.enrollment_id.starts_with("mch_"));
    assert!(!ssh_log.exists(), "enroll must never dial ssh");

    let enrolled2: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    assert_ne!(enrolled.record.enrollment_id, enrolled2.record.enrollment_id);

    let id = enrolled.record.enrollment_id;
    let probed: ProbeMachineRes =
        call_machines(&kernel, METHOD_PROBE, &ProbeMachineReq { enrollment_id: id.clone() }).await;
    assert!(probed.probe.reachable && probed.probe.os == "linux" && probed.probe.cpu_count == Some(8));

    set_machine_state(&kernel, &id, MachineState::Draining).await;
    let draining_err = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq { enrollment_id: id.clone() }).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(draining_err, KernelError::Plugin { ref code, .. } if code == "machine_draining"));

    set_machine_state(&kernel, &id, MachineState::Disabled).await;
    let disabled_err = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq { enrollment_id: id.clone() }).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(disabled_err, KernelError::Plugin { ref code, .. } if code == "machine_disabled"));

    let _: Value =
        call_machines(&kernel, METHOD_REMOVE, &RemoveMachineReq { enrollment_id: id.clone() }).await;
    let fetched: GetMachineRes =
        call_machines(&kernel, METHOD_GET, &GetMachineReq { enrollment_id: id }).await;
    assert!(fetched.machine.is_none());

    let listed: ListMachinesRes = kernel
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed.machines.len(), 1);
    kernel.unload(crate::ID).await.unwrap();
}

#[tokio::test]
async fn unmount_cancels_inflight_paused_probe_without_writing_result() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-pause",
        &format!(
            "#!/bin/sh\necho started > \"{}\"\nsleep 30\nprintf 'os=Linux\\narch=x86_64\\ncpu=4\\n'\n",
            started.display()
        ),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;

    let probe_kernel = Arc::clone(&kernel);
    let probe_id = id.clone();
    let probe_task = tokio::spawn(async move {
        probe_kernel
            .call_service(
                MACHINES_SERVICE,
                METHOD_PROBE,
                Payload::json(&ProbeMachineReq { enrollment_id: probe_id }).unwrap(),
            )
            .await
    });

    for _ in 0..100 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started.exists(), "fake ssh did not start");

    kernel.unload(crate::ID).await.unwrap();
    let probe_res = probe_task.await.unwrap();
    assert!(probe_res.is_err(), "unmounted probe must fail");

    let kv: KvGetRes = kernel
        .call_service(
            "service.storage",
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: crate::manifest::STORAGE_NAMESPACE.to_owned(),
                key: format!("probe:{id}"),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(kv.value.is_none(), "cancelled probe must not write probe result");
}

#[tokio::test]
async fn unmount_during_storage_read_aborts_without_dialing_or_writing() {
    let dir = tempfile::tempdir().unwrap();
    let dial_log = dir.path().join("dial.log");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-nodial",
        &format!(
            "#!/bin/sh\necho dialed > \"{}\"\nprintf 'os=Linux\\narch=x86_64\\ncpu=4\\n'\n",
            dial_log.display()
        ),
    );
    let storage = Arc::new(MemoryStorage::default());
    let kernel = Arc::new(Kernel::new());
    kernel
        .register_plugin(Arc::clone(&storage) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    let plugin = Arc::new(DynaMachinesNativePlugin::with_ssh_binaries(SshBinaries {
        ssh: fake_ssh,
    }));
    kernel
        .register_plugin(plugin, Payload::empty())
        .await
        .unwrap();

    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;

    let gate = storage.arm_pause_get();
    let probe_task = spawn_probe_call(&kernel, &id);
    gate.entered.notified().await;

    let unload_kernel = Arc::clone(&kernel);
    let unload_task = tokio::spawn(async move { unload_kernel.unload(crate::ID).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    gate.release.notify_one();

    unload_task.await.unwrap().unwrap();
    let probe_err = probe_task.await.unwrap().unwrap_err();
    assert!(matches!(probe_err, KernelError::Plugin { ref code, .. } if code == "not_mounted"));
    assert!(!dial_log.exists(), "probe must never dial ssh after unmount during storage read");

    let kv: KvGetRes = kernel
        .call_service(
            "service.storage",
            "kv_get",
            Payload::json(&KvGetReq {
                namespace: crate::manifest::STORAGE_NAMESPACE.to_owned(),
                key: format!("probe:{id}"),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(kv.value.is_none());
}

#[tokio::test]
async fn unmount_and_remount_same_plugin_instance_allows_subsequent_probe() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let mode = dir.path().join("mode");
    fs::write(&mode, "pause").unwrap();
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-remount",
        &format!(
            "#!/bin/sh\necho started > \"{}\"\nif [ \"$(cat \"{}\")\" = \"pause\" ]; then sleep 30; fi\nprintf 'os=Linux\\narch=x86_64\\ncpu=8\\n'\n",
            started.display(),
            mode.display()
        ),
    );
    let kernel = Arc::new(Kernel::new());
    kernel
        .register_plugin(Arc::new(MemoryStorage::default()), Payload::empty())
        .await
        .unwrap();
    let plugin = Arc::new(DynaMachinesNativePlugin::with_ssh_binaries(SshBinaries {
        ssh: fake_ssh,
    }));
    kernel
        .register_plugin(Arc::clone(&plugin) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();

    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;

    let paused_probe = spawn_probe_call(&kernel, &id);
    wait_for_file(&started).await;
    kernel.unload(crate::ID).await.unwrap();
    assert!(paused_probe.await.unwrap().is_err());

    fs::write(&mode, "fast").unwrap();
    kernel
        .register_plugin(plugin, Payload::empty())
        .await
        .unwrap();
    let probed: ProbeMachineRes =
        call_machines(&kernel, METHOD_PROBE, &ProbeMachineReq { enrollment_id: id }).await;
    assert!(probed.probe.reachable && probed.probe.cpu_count == Some(8));
}

fn spawn_probe_call(
    kernel: &Arc<Kernel>,
    enrollment_id: &str,
) -> tokio::task::JoinHandle<Result<Payload, KernelError>> {
    let kernel = Arc::clone(kernel);
    let id = enrollment_id.to_owned();
    tokio::spawn(async move {
        kernel
            .call_service(
                MACHINES_SERVICE,
                METHOD_PROBE,
                Payload::json(&ProbeMachineReq { enrollment_id: id }).unwrap(),
            )
            .await
    })
}

async fn wait_for_file(path: &Path) {
    for _ in 0..100 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(path.exists(), "timed out waiting for {}", path.display());
}

#[tokio::test]
async fn per_enrollment_gate_serializes_disable_and_queued_probe() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let dials = dir.path().join("dials");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-gate",
        &format!(
            "#!/bin/sh\necho dial >> \"{}\"\necho started > \"{}\"\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\nprintf 'os=Linux\\narch=x86_64\\ncpu=4\\n'\n",
            dials.display(),
            started.display(),
            release.display()
        ),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;

    let first_probe = spawn_probe_call(&kernel, &id);
    wait_for_file(&started).await;

    let k2 = Arc::clone(&kernel);
    let id2 = id.clone();
    let disable_task = tokio::spawn(async move {
        k2.call_service(
            MACHINES_SERVICE,
            METHOD_SET_STATE,
            Payload::json(&SetMachineStateReq {
                enrollment_id: id2,
                state: MachineState::Disabled,
            })
            .unwrap(),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let queued_probe = spawn_probe_call(&kernel, &id);
    tokio::time::sleep(Duration::from_millis(40)).await;
    fs::write(&release, "go").unwrap();

    assert!(first_probe.await.unwrap().is_ok());
    assert!(disable_task.await.unwrap().is_ok());
    let queued_err = queued_probe.await.unwrap().unwrap_err();
    assert!(matches!(queued_err, KernelError::Plugin { ref code, .. } if code == "machine_disabled"));
    assert_eq!(fs::read_to_string(&dials).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn set_state_after_remove_never_resurrects_enrollment() {
    let kernel = mount_test_kernel(SshBinaries::default()).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;
    let _: Value =
        call_machines(&kernel, METHOD_REMOVE, &RemoveMachineReq { enrollment_id: id.clone() }).await;
    let post_remove = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_SET_STATE,
            Payload::json(&SetMachineStateReq {
                enrollment_id: id.clone(),
                state: MachineState::Active,
            })
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(post_remove, KernelError::Plugin { ref code, .. } if code == "not_found"));
    let fetched: GetMachineRes =
        call_machines(&kernel, METHOD_GET, &GetMachineReq { enrollment_id: id }).await;
    assert!(fetched.machine.is_none());
}

#[tokio::test]
async fn settings_ui_renders_and_handles_enroll_probe_state_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        "#!/bin/sh\nprintf 'os=Darwin\\narch=arm64\\ncpu=12\\nmem_bytes=17179869184\\n'\n",
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;

    let empty = render_settings(&kernel).await;
    assert!(serde_json::to_string(&empty).unwrap().contains("No machines enrolled"));
    assert!(send_ui_action(&kernel, ACTION_ENROLL_OPEN, json!({})).await.ok);
    let submit = send_ui_action(&kernel, ACTION_ENROLL_SUBMIT, sample_enroll_ui_fields(1)).await;
    assert!(submit.ok, "{submit:?}");

    let listed: ListMachinesRes = kernel
        .call_service(SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let id = listed.machines[0].record.enrollment_id.clone();

    let after_enroll = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(after_enroll.contains("Mac Studio") && after_enroll.contains("Not probed yet"));
    assert!(after_enroll.contains(&format!("machine-probe-{id}")));

    assert!(send_ui_action(&kernel, ACTION_PROBE, json!({ "enrollment_id": id })).await.ok);
    let after_probe = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(after_probe.contains("macos · aarch64 · 12 CPU · 16 GB RAM"));

    assert!(
        send_ui_action(&kernel, ACTION_SET_STATE, json!({ "enrollment_id": id, "state": "draining" }))
            .await
            .ok
    );
    assert!(!serde_json::to_string(&render_settings(&kernel).await).unwrap().contains(&format!("machine-probe-{id}")));

    assert!(send_ui_action(&kernel, ACTION_REMOVE_ASK, json!({ "enrollment_id": id })).await.ok);
    assert!(serde_json::to_string(&render_settings(&kernel).await).unwrap().contains(&format!("machine-keep-{id}")));
    assert!(send_ui_action(&kernel, ACTION_REMOVE, json!({ "enrollment_id": id })).await.ok);
    assert!(serde_json::to_string(&render_settings(&kernel).await).unwrap().contains("No machines enrolled"));
}

#[tokio::test]
async fn out_of_order_remove_confirmations_reject_stale_and_delete_only_active_target() {
    let kernel = mount_test_kernel(SshBinaries::default()).await;
    let a: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let mut req_b = sample_enroll_req();
    req_b.slug = "mac-studio".to_owned();
    req_b.label = "Mac Studio".to_owned();
    let b: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &req_b).await;
    let id_a = a.record.enrollment_id;
    let id_b = b.record.enrollment_id;

    assert!(send_ui_action(&kernel, ACTION_REMOVE_ASK, json!({ "enrollment_id": id_a })).await.ok);
    assert!(send_ui_action(&kernel, ACTION_REMOVE_ASK, json!({ "enrollment_id": id_b })).await.ok);

    let stale = send_ui_action(&kernel, ACTION_REMOVE, json!({ "enrollment_id": id_a })).await;
    assert!(!stale.ok, "stale confirm for A must be rejected");
    let listed: ListMachinesRes = kernel
        .call_service(SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed.machines.len(), 2, "neither A nor B may be deleted on stale confirm");

    let confirm_b = send_ui_action(&kernel, ACTION_REMOVE, json!({ "enrollment_id": id_b })).await;
    assert!(confirm_b.ok, "{confirm_b:?}");
    let after: ListMachinesRes = kernel
        .call_service(SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(after.machines.len(), 1);
    assert_eq!(after.machines[0].record.enrollment_id, id_a);
}

fn sample_enroll_ui_fields(generation: u64) -> Value {
    json!({
        "fields": {
            field_id(generation, "slug"): "mac-studio",
            field_id(generation, "label"): "Mac Studio",
            field_id(generation, "destination"): "100.64.0.10",
            field_id(generation, "port"): "22",
            field_id(generation, "user"): "aria",
            field_id(generation, "identity_file"): "/etc/dynacho/id_ed25519",
            field_id(generation, "host_key"): SAMPLE_KEY_A
        }
    })
}

async fn render_settings(kernel: &Kernel) -> UiSurface {
    kernel
        .call_service(
            SERVICE,
            "render_ui",
            Payload::json(&json!({ "slot": SLOT_SETTINGS })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn send_ui_action(kernel: &Kernel, action_id: &str, payload: Value) -> UiActionRes {
    kernel
        .call_service(
            SERVICE,
            "ui_action",
            Payload::json(&UiActionReq {
                surface_id: "dyna.machines.settings".to_owned(),
                plugin_id: crate::ID.to_owned(),
                service: SERVICE.to_owned(),
                action_id: action_id.to_owned(),
                payload,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

fn peer_from_profile(profile: &SshProfile) -> ExpectedPeer {
    ExpectedPeer {
        destination: profile.destination.clone(),
        port: profile.port,
        user: profile.user.clone(),
        host_key: profile.host_key.clone(),
    }
}

#[test]
fn posix_cwd_quoting_escapes_single_quotes_and_metacharacters() {
    assert_eq!(posix_single_quote("/srv/app"), "'/srv/app'");
    assert_eq!(
        posix_single_quote("/srv/aria's dir/$(rm -rf /)"),
        "'/srv/aria'\\''s dir/$(rm -rf /)'"
    );
    assert_eq!(build_remote_command("uname -a", None), "uname -a");
    assert_eq!(
        build_remote_command("pwd", Some("/tmp/a'b c")),
        "cd '/tmp/a'\\''b c' && pwd"
    );
}

#[tokio::test]
async fn exec_shell_refuses_peer_mismatch_and_non_active_states() {
    let dir = tempfile::tempdir().unwrap();
    let dial_log = dir.path().join("dial.log");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-exec-refuse",
        &format!("#!/bin/sh\necho dialed >> \"{}\"\n", dial_log.display()),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;
    let good_peer = peer_from_profile(&enrolled.record.exec_ssh);

    let mut wrong_host_key = good_peer.clone();
    wrong_host_key.host_key = SAMPLE_KEY_B.to_owned();
    let mut wrong_dest = good_peer.clone();
    wrong_dest.destination = "100.64.0.99".to_owned();
    let mut wrong_port = good_peer.clone();
    wrong_port.port = 2222;
    let mut wrong_user = good_peer.clone();
    wrong_user.user = "other".to_owned();

    for peer in [wrong_host_key, wrong_dest, wrong_port, wrong_user] {
        let err = kernel
            .call_service(
                MACHINES_SERVICE,
                METHOD_EXEC_SHELL,
                Payload::json(&ExecShellReq {
                    enrollment_id: id.clone(),
                    expected_peer: peer,
                    command: "echo hi".to_owned(),
                    cwd: None,
                    timeout_ms: None,
                    max_output_bytes: None,
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "peer_mismatch"));
    }

    set_machine_state(&kernel, &id, MachineState::Draining).await;
    let draining = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_EXEC_SHELL,
            Payload::json(&ExecShellReq {
                enrollment_id: id.clone(),
                expected_peer: good_peer.clone(),
                command: "echo hi".to_owned(),
                cwd: None,
                timeout_ms: None,
                max_output_bytes: None,
            })
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(draining, KernelError::Plugin { ref code, .. } if code == "machine_draining"));

    set_machine_state(&kernel, &id, MachineState::Disabled).await;
    let disabled = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_EXEC_SHELL,
            Payload::json(&ExecShellReq {
                enrollment_id: id,
                expected_peer: good_peer,
                command: "echo hi".to_owned(),
                cwd: None,
                timeout_ms: None,
                max_output_bytes: None,
            })
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(disabled, KernelError::Plugin { ref code, .. } if code == "machine_disabled"));
    assert!(!dial_log.exists(), "refused exec_shell must never dial ssh");
}

#[tokio::test]
async fn exec_shell_maps_exit_codes_timeout_and_output_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let captured_cmd = dir.path().join("cmd.txt");
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh-exec",
        &format!(
            "#!/bin/sh\nfor last; do :; done\nprintf '%s' \"$last\" > \"{}\"\ncase \"$last\" in\n  *EXIT_OK*) printf 'hello\\n'; printf 'warn\\n' >&2; exit 0 ;;\n  *EXIT_FAIL*) printf 'boom\\n' >&2; exit 7 ;;\n  *EXIT_255*) printf 'Connection closed\\n' >&2; exit 255 ;;\n  *SLEEP_LONG*) sleep 5; exit 0 ;;\n  *BIG_OUT*) printf '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ'; exit 0 ;;\nesac\nexit 0\n",
            captured_cmd.display()
        ),
    );
    let kernel = mount_test_kernel(SshBinaries { ssh: fake_ssh }).await;
    let enrolled: EnrollMachineRes = call_machines(&kernel, METHOD_ENROLL, &sample_enroll_req()).await;
    let id = enrolled.record.enrollment_id;
    let peer = peer_from_profile(&enrolled.record.exec_ssh);

    let ok_res: ExecShellRes = call_machines(
        &kernel,
        METHOD_EXEC_SHELL,
        &ExecShellReq {
            enrollment_id: id.clone(),
            expected_peer: peer.clone(),
            command: "EXIT_OK".to_owned(),
            cwd: Some("/srv/my'dir".to_owned()),
            timeout_ms: None,
            max_output_bytes: None,
        },
    )
    .await;
    assert!(ok_res.ok);
    assert_eq!(ok_res.status, ExecStatus::Done);
    assert_eq!(ok_res.exit_code, Some(0));
    assert_eq!(ok_res.stdout, "hello\n");
    assert_eq!(ok_res.stderr, "warn\n");
    assert!(!ok_res.truncated);
    assert_eq!(
        fs::read_to_string(&captured_cmd).unwrap(),
        "cd '/srv/my'\\''dir' && EXIT_OK"
    );

    let fail_res: ExecShellRes = call_machines(
        &kernel,
        METHOD_EXEC_SHELL,
        &ExecShellReq {
            enrollment_id: id.clone(),
            expected_peer: peer.clone(),
            command: "EXIT_FAIL".to_owned(),
            cwd: None,
            timeout_ms: None,
            max_output_bytes: None,
        },
    )
    .await;
    assert!(!fail_res.ok);
    assert_eq!(fail_res.status, ExecStatus::Failed);
    assert_eq!(fail_res.exit_code, Some(7));
    assert_eq!(fail_res.stderr, "boom\n");

    let ssh_drop: ExecShellRes = call_machines(
        &kernel,
        METHOD_EXEC_SHELL,
        &ExecShellReq {
            enrollment_id: id.clone(),
            expected_peer: peer.clone(),
            command: "EXIT_255".to_owned(),
            cwd: None,
            timeout_ms: None,
            max_output_bytes: None,
        },
    )
    .await;
    assert!(!ssh_drop.ok);
    assert_eq!(ssh_drop.status, ExecStatus::UnknownInterrupted);
    assert_eq!(ssh_drop.exit_code, None);

    let timed_out: ExecShellRes = call_machines(
        &kernel,
        METHOD_EXEC_SHELL,
        &ExecShellReq {
            enrollment_id: id.clone(),
            expected_peer: peer.clone(),
            command: "SLEEP_LONG".to_owned(),
            cwd: None,
            timeout_ms: Some(1_000),
            max_output_bytes: None,
        },
    )
    .await;
    assert!(!timed_out.ok);
    assert_eq!(timed_out.status, ExecStatus::UnknownInterrupted);
    assert_eq!(timed_out.exit_code, None);

    let capped: ExecShellRes = call_machines(
        &kernel,
        METHOD_EXEC_SHELL,
        &ExecShellReq {
            enrollment_id: id,
            expected_peer: peer,
            command: "BIG_OUT".to_owned(),
            cwd: None,
            timeout_ms: None,
            max_output_bytes: Some(16),
        },
    )
    .await;
    assert!(capped.ok);
    assert_eq!(capped.status, ExecStatus::Done);
    assert!(capped.truncated);
    assert_eq!(capped.stdout.len(), 16);
    assert_eq!(capped.stdout, "0123456789abcdef");
}
