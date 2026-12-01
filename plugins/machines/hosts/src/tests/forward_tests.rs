use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[test]
fn tcp_forward_local_returns_direct_ports_without_ssh() {
    let host = FakeHost::default();
    let local_res: ForwardOpenRes = decode(ok(
        &host,
        "forward_open",
        json!({
            "forward_id": "podman:local-box",
            "host_id": "local",
            "spec": { "kind": "tcp", "remote_port": 9001, "reverse_tcp": { "proxy": 7791 } },
            "ttl_secs": 60
        }),
    ))
    .unwrap();
    assert_eq!(local_res.local_addr.as_deref(), Some("127.0.0.1:9001"));
    assert_eq!(local_res.local_port, Some(9001));
    assert_eq!(local_res.reverse_ports.get("proxy"), Some(&7791));
    assert!(host.shell_commands().is_empty());
}

#[test]
fn tcp_forward_remote_opens_reuses_checks_and_closes() {
    let host = FakeHost::default();
    let _ = ok(
        &host,
        "add_host",
        json!({ "id": "ovh", "label": "OVH", "ssh_target": "dyna@ovh" }),
    );
    let req = |ttl: u64| {
        json!({
            "forward_id": "podman:box-1",
            "host_id": "ovh",
            "spec": { "kind": "tcp", "remote_port": 4000, "reverse_tcp": { "proxy": 7791, "link": 8800 } },
            "ttl_secs": ttl
        })
    };
    let opened: ForwardOpenRes = decode(ok(&host, "forward_open", req(60))).unwrap();
    assert!(opened.active);
    let lp = opened.local_port.unwrap();
    assert_eq!(opened.local_addr.as_deref(), Some(format!("127.0.0.1:{lp}").as_str()));
    assert_eq!(opened.expires_at, Some(1_060));

    let reused: ForwardOpenRes = decode(ok(&host, "forward_open", req(120))).unwrap();
    assert_eq!(reused.local_port, Some(lp));
    assert_eq!(reused.expires_at, Some(1_120));

    let checked: ForwardCheckRes =
        decode(ok(&host, "forward_check", json!({ "forward_id": "podman:box-1" }))).unwrap();
    assert!(checked.active);

    let _ = ok(&host, "forward_close", json!({ "forward_id": "podman:box-1" }));
    let after: ForwardCheckRes =
        decode(ok(&host, "forward_check", json!({ "forward_id": "podman:box-1" }))).unwrap();
    assert!(!after.active);
}

#[test]
fn tcp_forward_retries_on_port_collision_and_sweep_closes_expired() {
    let host = FakeHost::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    host.set_shell(move |req| {
        if req.command.contains("/proc/meminfo") {
            return ShellRunRes {
                stdout: "4\nMemTotal: 8388608 kB\nMemAvailable: 8388608 kB\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            };
        }
        if req.command.contains("ssh -fN -M") && attempts_clone.fetch_add(1, Ordering::SeqCst) < 2 {
            return ShellRunRes {
                stdout: String::new(),
                stderr: "bind: address already in use".to_owned(),
                exit_code: 255,
            };
        }
        ShellRunRes { stdout: String::new(), stderr: String::new(), exit_code: 0 }
    });
    let _ = ok(&host, "add_host", json!({ "id": "ovh", "label": "OVH", "ssh_target": "dyna@ovh" }));
    let opened: ForwardOpenRes = decode(ok(
        &host,
        "forward_open",
        json!({
            "forward_id": "podman:retry-box",
            "host_id": "ovh",
            "spec": { "kind": "tcp", "remote_port": 4000, "reverse_tcp": {} },
            "ttl_secs": 30
        }),
    ))
    .unwrap();
    assert!(opened.active);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    host.set_now(1_050);
    run(api::on_event(&host, &Gate::default(), TOPIC_FORWARD_SWEEP));
    assert!(
        host.shell_commands()
            .iter()
            .any(|c| c.contains("-O exit") && c.contains("podman-retry-box.sock"))
    );
    let checked: ForwardCheckRes =
        decode(ok(&host, "forward_check", json!({ "forward_id": "podman:retry-box" }))).unwrap();
    assert!(!checked.active);
}

fn setup_reverse_unix_host() -> FakeHost {
    let host = FakeHost::default();
    let unit_active = Arc::new(AtomicUsize::new(0));
    let active_clone = Arc::clone(&unit_active);
    host.set_shell(move |req| {
        if req.command.contains("/proc/meminfo") {
            return ShellRunRes {
                stdout: "4\nMemTotal: 8388608 kB\nMemAvailable: 8388608 kB\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            };
        }
        if req.command.contains("is-active") {
            let code = if active_clone.load(Ordering::SeqCst) > 0 { 0 } else { 3 };
            return ShellRunRes { stdout: String::new(), stderr: String::new(), exit_code: code };
        }
        if req.command.contains("systemd-run --user") {
            active_clone.store(1, Ordering::SeqCst);
        }
        ShellRunRes { stdout: String::new(), stderr: String::new(), exit_code: 0 }
    });
    let _ = ok(&host, "add_host", json!({ "id": "ovh", "label": "OVH", "ssh_target": "dyna@ovh" }));
    host
}

#[test]
fn reverse_unix_forward_starts_systemd_unit_and_stays_persistent_across_sweep() {
    let host = setup_reverse_unix_host();
    let opened: ForwardOpenRes = decode(ok(
        &host,
        "forward_open",
        json!({
            "forward_id": "sharedfs:inst:ovh",
            "host_id": "ovh",
            "spec": ForwardSpec::ReverseUnix {
                local_socket: "/tmp/local.sock".to_owned(),
                remote_socket: "/tmp/remote.sock".to_owned(),
                unit_name: "dynacho-sharefs-fwd-inst-ovh.service".to_owned(),
            }
        }),
    ))
    .unwrap();
    assert!(opened.active);
    assert_eq!(opened.expires_at, None);
    assert!(
        host.shell_commands()
            .iter()
            .any(|c| c.contains("StreamLocalBindUnlink=yes") && c.contains("systemd-run --user"))
    );

    host.set_now(9_999);
    run(api::on_event(&host, &Gate::default(), TOPIC_FORWARD_SWEEP));
    let checked: ForwardCheckRes =
        decode(ok(&host, "forward_check", json!({ "forward_id": "sharedfs:inst:ovh" }))).unwrap();
    assert!(checked.active);

    let _ = ok(&host, "forward_close", json!({ "forward_id": "sharedfs:inst:ovh" }));
    assert!(
        host.shell_commands()
            .iter()
            .any(|c| c.contains("systemctl --user stop dynacho-sharefs-fwd-inst-ovh.service"))
    );
}
