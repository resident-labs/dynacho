use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::shell::{alive_command, kill_command, start_command};

#[test]
fn real_shell_probes_and_signals_a_group_and_cancels_unstarted_work() {
    let output = Command::new("mktemp").arg("-d").output().unwrap();
    assert!(output.status.success());
    let dir = String::from_utf8(output.stdout).unwrap();
    let dir = dir.trim();
    let sh = |command: &str| Command::new("sh").args(["-c", command]).status().unwrap();
    // Create the group ourselves so its leader can be reaped before the liveness probe.
    let mut child = Command::new("sleep")
        .arg("5")
        .process_group(0)
        .spawn()
        .unwrap();
    fs::write(format!("{dir}/pid"), child.id().to_string()).unwrap();
    assert!(sh(&alive_command(dir)).success());
    assert!(sh(&kill_command(dir)).success());
    assert!(!child.wait().unwrap().success());
    assert!(!sh(&alive_command(dir)).success());

    // Leave the Stop marker but remove the first group's PID. The next launcher
    // can publish its PID and acknowledge start; it must not run the user script.
    fs::remove_file(format!("{dir}/pid")).unwrap();
    assert!(sh(&start_command(dir, "touch \"$d/was-run\"; exit 0")).success());
    assert!(
        Command::new("timeout")
            .args([
                "2",
                "sh",
                "-c",
                "while [ ! -f \"$1/exit\" ]; do sleep 0.05; done",
                "sh",
                dir,
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        fs::read_to_string(format!("{dir}/exit"))
            .unwrap()
            .starts_with("130 ")
    );
    assert!(!fs::exists(format!("{dir}/was-run")).unwrap());
    fs::remove_dir_all(dir).unwrap();
}
