use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::shell::{probe_command, start_command};

#[test]
fn real_shell_probes_and_signals_a_group_and_refuses_expired_launch() {
    let output = Command::new("mktemp").arg("-d").output().unwrap();
    assert!(output.status.success());
    let dir = String::from_utf8(output.stdout).unwrap();
    let dir = dir.trim();
    let sh = |command: &str| {
        let out = Command::new("sh").args(["-c", command]).output().unwrap();
        assert!(out.status.success(), "{command}: {:?}", out.stderr);
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(sh(&probe_command(dir, true)), "pending\n");
    // Create the group ourselves so its leader is reaped before the final probe.
    let mut child = Command::new("sleep")
        .arg("5")
        .process_group(0)
        .spawn()
        .unwrap();
    fs::write(format!("{dir}/pid"), child.id().to_string()).unwrap();
    assert_eq!(sh(&probe_command(dir, false)), "alive\n");
    assert_eq!(sh(&probe_command(dir, true)), "alive\n");
    assert!(!child.wait().unwrap().success());
    assert_eq!(sh(&probe_command(dir, true)), "gone\n");

    fs::remove_file(format!("{dir}/pid")).unwrap();
    sh(&start_command(dir, "touch \"$d/was-run\"; exit 0", 0));
    sh(&format!(
        "timeout 2 sh -c 'while [ ! -f \"$1/exit\" ]; do sleep 0.05; done' sh '{dir}'"
    ));
    assert!(sh(&probe_command(dir, true)).starts_with("exit 125 "));
    assert!(!fs::exists(format!("{dir}/was-run")).unwrap());
    fs::remove_dir_all(dir).unwrap();
}
