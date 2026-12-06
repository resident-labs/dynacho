#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dyna_machines_contracts::{
    EnrollMachineReq, EnrollMachineRes, GetMachineReq, GetMachineRes, ListMachinesRes,
    MACHINES_SERVICE, METHOD_ENROLL, METHOD_GET, METHOD_LIST, METHOD_PROBE, METHOD_REMOVE,
    METHOD_SET_STATE, MachineState, ProbeMachineReq, ProbeMachineRes, RemoveMachineReq,
    SetMachineStateReq, SshProfile,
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
use crate::ssh::{ROLE_EXEC, SshBinaries, SshTransport, build_probe_args, profile_trust_hash};
use crate::validate::validate_enrollment;
use crate::{DynaMachinesNativePlugin, SERVICE};

#[derive(Default)]
struct MemoryStorage {
    data: Mutex<BTreeMap<(String, String), Value>>,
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
        known_hosts_file: "/etc/dynacho/known_hosts".to_owned(),
        host_key_fingerprint: "SHA256:expectedFingerprint123".to_owned(),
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

async fn mount_test_kernel(dir: &Path, binaries: SshBinaries) -> Kernel {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(MemoryStorage::default()), Payload::empty())
        .await
        .unwrap();
    let plugin = DynaMachinesNativePlugin::with_ssh_binaries(dir.join("sock"), binaries);
    kernel
        .register_plugin(Arc::new(plugin), Payload::empty())
        .await
        .unwrap();
    kernel
}

#[test]
fn probe_parser_handles_linux_macos_and_partial_outputs() {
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
    let parsed = validate_enrollment(valid).unwrap();
    assert_eq!(parsed.slug, "ovh-rise_5");
    assert_eq!(parsed.label, "OVH Rise 5");
    assert_eq!(parsed.state, MachineState::Active);

    let bad_cases: Vec<Box<dyn Fn(&mut EnrollMachineReq)>> = vec![
        Box::new(|r| r.slug = String::new()),
        Box::new(|r| r.slug = "Upper".to_owned()),
        Box::new(|r| r.slug = "bad slug".to_owned()),
        Box::new(|r| r.label = "bad\nlabel".to_owned()),
        Box::new(|r| r.exec_ssh.destination = "-oProxyCommand=bad".to_owned()),
        Box::new(|r| r.exec_ssh.destination = "host name".to_owned()),
        Box::new(|r| r.exec_ssh.port = 0),
        Box::new(|r| r.exec_ssh.user = "-root".to_owned()),
        Box::new(|r| r.exec_ssh.identity_file = "relative/key".to_owned()),
        Box::new(|r| r.exec_ssh.known_hosts_file = "known_hosts".to_owned()),
        Box::new(|r| r.exec_ssh.host_key_fingerprint = "MD5:abc".to_owned()),
        Box::new(|r| r.exec_ssh.host_key_fingerprint = "SHA256:".to_owned()),
        Box::new(|r| r.exec_ssh.host_key_fingerprint = "SHA256:bad space".to_owned()),
    ];
    for mutate in bad_cases {
        let mut req = sample_enroll_req();
        mutate(&mut req);
        assert!(validate_enrollment(req).is_err());
    }
}

#[test]
fn ssh_probe_args_and_control_path_pin_all_security_options() {
    let profile = sample_ssh();
    let transport = SshTransport::new(PathBuf::from("/tmp/dm-test"), SshBinaries::default());
    let path = transport.control_path("mch_1", ROLE_EXEC, &profile);
    assert!(path.to_string_lossy().len() < 80, "path too long: {path:?}");

    let args = build_probe_args(&profile, &path);
    assert!(args.windows(2).any(|w| w == ["-F", "/dev/null"]));
    assert!(args.contains(&"BatchMode=yes".to_owned()));
    assert!(args.contains(&"ConnectTimeout=10".to_owned()));
    assert!(args.contains(&"StrictHostKeyChecking=yes".to_owned()));
    assert!(args.contains(&format!("UserKnownHostsFile={}", profile.known_hosts_file)));
    assert!(args.contains(&"IdentitiesOnly=yes".to_owned()));
    assert!(args.contains(&"ForwardAgent=no".to_owned()));
    assert!(args.contains(&"ClearAllForwardings=yes".to_owned()));
    assert!(args.contains(&"ControlMaster=auto".to_owned()));
    assert!(args.contains(&"ControlPersist=60s".to_owned()));
    assert!(args.contains(&format!("ControlPath={}", path.display())));
    assert!(args.windows(2).any(|w| w == ["-i", &profile.identity_file]));
    assert!(args.windows(2).any(|w| w == ["-p", "22"]));
    assert!(args.windows(2).any(|w| w == ["--", "dyna@100.64.0.10"]));
    for forbidden in ["-R", "-L", "-D", "-A"] {
        assert!(!args.contains(&forbidden.to_owned()), "forbidden flag {forbidden}");
    }

    let base = profile_trust_hash("mch_1", ROLE_EXEC, &profile);
    assert_ne!(base, profile_trust_hash("mch_2", ROLE_EXEC, &profile));
    assert_ne!(base, profile_trust_hash("mch_1", "other", &profile));
    let mut changed = profile.clone();
    changed.port = 2222;
    assert_ne!(base, profile_trust_hash("mch_1", ROLE_EXEC, &changed));
    let mut changed_fp = profile;
    changed_fp.host_key_fingerprint = "SHA256:different".to_owned();
    assert_ne!(base, profile_trust_hash("mch_1", ROLE_EXEC, &changed_fp));
}

#[tokio::test]
async fn enroll_probe_lifecycle_and_master_retirement_with_fake_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let ssh_log = dir.path().join("ssh.log");
    let fake_keygen = write_script(
        dir.path(),
        "fake-keygen",
        "#!/bin/sh\nif [ \"$1\" = \"-F\" ]; then\n  echo \"# Host 100.64.0.10 found\"\n  echo \"100.64.0.10 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\"\n  exit 0\nfi\nif [ \"$1\" = \"-l\" ]; then\n  cat >/dev/null\n  echo \"256 SHA256:expectedFingerprint123 100.64.0.10 (ED25519)\"\n  exit 0\nfi\nexit 1\n",
    );
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\ncase \"$*\" in\n  *\"-O exit\"*) exit 0 ;;\nesac\nprintf 'os=Linux\\narch=x86_64\\ncpu=8\\nmem_kb_total=16384000\\nmem_kb_free=8192000\\n'\n",
            ssh_log.display()
        ),
    );
    let kernel = mount_test_kernel(
        dir.path(),
        SshBinaries {
            ssh: fake_ssh,
            ssh_keygen: fake_keygen,
        },
    )
    .await;

    let enrolled: EnrollMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_ENROLL,
            Payload::json(&sample_enroll_req()).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(enrolled.record.enrollment_id.starts_with("mch_"));
    assert!(!ssh_log.exists(), "enroll must never dial ssh");

    let enrolled2: EnrollMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_ENROLL,
            Payload::json(&sample_enroll_req()).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_ne!(enrolled.record.enrollment_id, enrolled2.record.enrollment_id);

    let probed: ProbeMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(probed.probe.reachable);
    assert_eq!(probed.probe.os, "linux");
    assert_eq!(probed.probe.cpu_count, Some(8));

    let _: Value = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_SET_STATE,
            Payload::json(&SetMachineStateReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
                state: MachineState::Draining,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let draining_probe: ProbeMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(draining_probe.probe.reachable);

    let _: Value = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_SET_STATE,
            Payload::json(&SetMachineStateReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
                state: MachineState::Disabled,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let log_after_disable = fs::read_to_string(&ssh_log).unwrap();
    assert!(
        log_after_disable.contains("-O exit"),
        "disabling must retire ControlMaster: {log_after_disable}"
    );

    let disabled_err = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(disabled_err, KernelError::Plugin { ref code, .. } if code == "machine_disabled"),
        "unexpected error: {disabled_err:?}"
    );

    let _: Value = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_REMOVE,
            Payload::json(&RemoveMachineReq {
                enrollment_id: enrolled.record.enrollment_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let fetched: GetMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_GET,
            Payload::json(&GetMachineReq {
                enrollment_id: enrolled.record.enrollment_id,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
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
async fn probe_rejects_mismatched_host_key_without_dialing_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let ssh_log = dir.path().join("ssh.log");
    let fake_keygen = write_script(
        dir.path(),
        "fake-keygen",
        "#!/bin/sh\nif [ \"$1\" = \"-F\" ]; then\n  echo \"100.64.0.10 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\"\n  exit 0\nfi\nif [ \"$1\" = \"-l\" ]; then\n  cat >/dev/null\n  echo \"256 SHA256:wrongFingerprint999 100.64.0.10 (ED25519)\"\n  exit 0\nfi\nexit 1\n",
    );
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        &format!("#!/bin/sh\necho dialed >> \"{}\"\nexit 0\n", ssh_log.display()),
    );
    let kernel = mount_test_kernel(
        dir.path(),
        SshBinaries {
            ssh: fake_ssh,
            ssh_keygen: fake_keygen,
        },
    )
    .await;
    let enrolled: EnrollMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_ENROLL,
            Payload::json(&sample_enroll_req()).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let probed: ProbeMachineRes = kernel
        .call_service(
            MACHINES_SERVICE,
            METHOD_PROBE,
            Payload::json(&ProbeMachineReq {
                enrollment_id: enrolled.record.enrollment_id,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(!probed.probe.reachable);
    assert!(
        probed
            .probe
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("fingerprint mismatch")
    );
    assert!(!ssh_log.exists(), "ssh must not be invoked on fingerprint mismatch");
}

#[tokio::test]
async fn settings_ui_renders_and_handles_enroll_probe_state_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let fake_keygen = write_script(
        dir.path(),
        "fake-keygen",
        "#!/bin/sh\nif [ \"$1\" = \"-F\" ]; then\n  echo \"100.64.0.10 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\"\n  exit 0\nfi\nif [ \"$1\" = \"-l\" ]; then\n  cat >/dev/null\n  echo \"256 SHA256:expectedFingerprint123 100.64.0.10 (ED25519)\"\n  exit 0\nfi\nexit 1\n",
    );
    let fake_ssh = write_script(
        dir.path(),
        "fake-ssh",
        "#!/bin/sh\nprintf 'os=Darwin\\narch=arm64\\ncpu=12\\nmem_bytes=17179869184\\n'\n",
    );
    let kernel = mount_test_kernel(
        dir.path(),
        SshBinaries {
            ssh: fake_ssh,
            ssh_keygen: fake_keygen,
        },
    )
    .await;

    let empty = render_settings(&kernel).await;
    assert!(serde_json::to_string(&empty).unwrap().contains("No machines enrolled"));

    let opened = send_ui_action(&kernel, ACTION_ENROLL_OPEN, json!({})).await;
    assert!(opened.ok);
    let submit = send_ui_action(
        &kernel,
        ACTION_ENROLL_SUBMIT,
        json!({
            "fields": {
                field_id(1, "slug"): "mac-studio",
                field_id(1, "label"): "Mac Studio",
                field_id(1, "destination"): "100.64.0.10",
                field_id(1, "port"): "22",
                field_id(1, "user"): "aria",
                field_id(1, "identity_file"): "/etc/dynacho/id_ed25519",
                field_id(1, "known_hosts_file"): "/etc/dynacho/known_hosts",
                field_id(1, "host_key_fingerprint"): "SHA256:expectedFingerprint123"
            }
        }),
    )
    .await;
    assert!(submit.ok, "{submit:?}");

    let listed: ListMachinesRes = kernel
        .call_service(SERVICE, METHOD_LIST, Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let id = listed.machines[0].record.enrollment_id.clone();

    let after_enroll = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(after_enroll.contains("Mac Studio"));
    assert!(after_enroll.contains("Not probed yet"));
    assert!(after_enroll.contains(&format!("machine-probe-{id}")));

    let probed = send_ui_action(&kernel, ACTION_PROBE, json!({ "enrollment_id": id })).await;
    assert!(probed.ok);
    let after_probe = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(after_probe.contains("macos · aarch64 · 12 CPU · 16384 MB RAM"));

    let disabled = send_ui_action(
        &kernel,
        ACTION_SET_STATE,
        json!({ "enrollment_id": id, "state": "disabled" }),
    )
    .await;
    assert!(disabled.ok);
    let after_disable = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(!after_disable.contains(&format!("machine-probe-{id}")));

    let ask = send_ui_action(&kernel, ACTION_REMOVE_ASK, json!({ "enrollment_id": id })).await;
    assert!(ask.ok);
    let asking = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(asking.contains(&format!("machine-keep-{id}")));

    let removed = send_ui_action(&kernel, ACTION_REMOVE, json!({})).await;
    assert!(removed.ok);
    let final_view = serde_json::to_string(&render_settings(&kernel).await).unwrap();
    assert!(final_view.contains("No machines enrolled"));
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
