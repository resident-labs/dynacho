use std::error::Error;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::shell::{free_space_command, probe_command, sandbox_start_command, start_command};

const WAIT: Duration = Duration::from_secs(5);

async fn shell_output(shell: &str, command: &str) -> Result<String, Box<dyn Error>> {
    let mut process = Command::new(shell);
    process.args(["-c", command]).kill_on_drop(true);
    let out = timeout(WAIT, process.output()).await??;
    assert!(out.status.success(), "{shell}: {command}: {:?}", out.stderr);
    Ok(String::from_utf8(out.stdout)?)
}

#[tokio::test]
async fn foreground_launch_collects_a_delayed_exit_in_the_same_shell_exec()
-> Result<(), Box<dyn Error>> {
    for code in [0, 7] {
        let dir = shell_output("sh", "mktemp -d").await?;
        let dir = dir.trim();
        let expiry = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?
            + Duration::from_secs(30);
        let launch = start_command(
            dir,
            &format!("sleep 0.5; printf 'late output\\n'; exit {code}"),
            i64::try_from(expiry.as_millis())?,
        );
        let marker = "@dyna-job-result:fixture@";
        let command = sandbox_start_command(&launch, marker, Some(3_000));
        let result = shell_output("sh", &command).await;
        let record = fs::read_to_string(format!("{dir}/exit"));
        fs::remove_dir_all(dir)?;
        let record = record?;
        let (exit_code, _) = record.split_once(' ').ok_or("missing exit timestamp")?;
        assert_eq!(exit_code.parse::<i32>()?, code);
        assert_eq!(
            result?.trim_end(),
            format!("{marker}{} bGF0ZSBvdXRwdXQK{marker}", record.trim_end())
        );
    }
    Ok(())
}

fn waiting_child(group: i32) -> std::io::Result<Child> {
    Command::new("cat")
        .process_group(group)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

#[tokio::test]
async fn real_shell_probes_and_signals_a_group_and_refuses_expired_launch()
-> Result<(), Box<dyn Error>> {
    let dir = shell_output("sh", "mktemp -d").await?;
    let dir = dir.trim();
    for shell in ["sh", "bash"] {
        assert_eq!(shell_output(shell, "command -v kill").await?, "kill\n");
        assert_eq!(
            shell_output(shell, &probe_command(dir, true)).await?,
            "pending\n"
        );
        let mut leader = waiting_child(0)?;
        let pid = leader.id().ok_or("missing target process ID")?;
        assert!(pid > 1);
        let mut member = waiting_child(i32::try_from(pid)?)?;
        let mut bystander = waiting_child(0)?;
        let _leader_input = leader.stdin.take().ok_or("missing leader stdin pipe")?;
        let _member_input = member.stdin.take().ok_or("missing member stdin pipe")?;
        fs::write(format!("{dir}/pid"), pid.to_string())?;
        let exit = format!("{dir}/exit");
        fs::write(&exit, "")?;
        assert_eq!(
            shell_output(shell, &probe_command(dir, true)).await?,
            "alive\n"
        );
        assert!(leader.try_wait()?.is_none());
        assert!(member.try_wait()?.is_none());
        fs::remove_file(&exit)?;
        assert_eq!(
            shell_output(shell, &probe_command(dir, true)).await?,
            "alive\n"
        );
        assert_eq!(timeout(WAIT, leader.wait()).await??.signal(), Some(9));
        assert_eq!(timeout(WAIT, member.wait()).await??.signal(), Some(9));
        assert!(bystander.try_wait()?.is_none());
        bystander.kill().await?;
        assert_eq!(
            shell_output(shell, &probe_command(dir, true)).await?,
            "gone\n"
        );
        fs::write(&exit, "garbled\n")?;
        assert_eq!(
            shell_output(shell, &probe_command(dir, false)).await?,
            "gone\n"
        );
        fs::remove_file(&exit)?;
        fs::remove_file(format!("{dir}/pid"))?;
    }
    shell_output("sh", &start_command(dir, "touch \"$d/was-run\"; exit 0", 0)).await?;
    shell_output(
        "sh",
        &format!("timeout 2 sh -c 'while [ ! -f \"$1/exit\" ]; do sleep 0.05; done' sh '{dir}'"),
    )
    .await?;
    assert!(
        shell_output("sh", &probe_command(dir, true))
            .await?
            .starts_with("exit 125 ")
    );
    assert!(!fs::exists(format!("{dir}/was-run"))?);
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn stop_probe_does_not_signal_a_reused_group() -> Result<(), Box<dyn Error>> {
    let dir = shell_output("sh", "mktemp -d").await?;
    let dir = dir.trim();
    let mut bystander = waiting_child(0)?;
    let pid = bystander.id().ok_or("missing bystander PID")?;
    fs::write(
        format!("{dir}/pid"),
        format!("{pid} 0 00000000-0000-0000-0000-000000000000\n"),
    )?;
    let command = format!(
        r#"kill() {{ if [ "$1" = -KILL ]; then echo unexpected-signal; else command kill "$@"; fi; }}; {}"#,
        probe_command(dir, true)
    );
    assert_eq!(shell_output("sh", &command).await?, "unverified\n");
    let cleanup_race = format!(
        r#"cat() {{ command cat "$@"; case "$1" in */pid) rm -rf "${{1%/pid}}";; esac; }}; {command}"#,
    );
    let result = shell_output("sh", &cleanup_race).await?;
    assert!(bystander.try_wait()?.is_none());
    assert!(!fs::exists(dir)?);
    assert_eq!(result, "unverified\n");
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn launch_records_identity_and_stop_checks_both_fields() -> Result<(), Box<dyn Error>> {
    let dir = shell_output("sh", "mktemp -d").await?;
    let dir = dir.trim();
    let result = check_recorded_identity(dir).await;
    fs::remove_dir_all(dir)?;
    result
}

#[cfg(target_os = "linux")]
async fn check_recorded_identity(dir: &str) -> Result<(), Box<dyn Error>> {
    if !fs::exists("/proc/sys/kernel/random/boot_id")? {
        return Ok(());
    }
    let expiry = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?
        + Duration::from_secs(30))
    .as_millis();
    shell_output("sh", &start_command(dir, "sleep 4", i64::try_from(expiry)?)).await?;
    let path = format!("{dir}/pid");
    let identity = fs::read_to_string(&path)?;
    let pid = identity.split_once(' ').ok_or("missing identity")?.0;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let ticks = stat
        .rsplit_once(") ")
        .ok_or("missing stat comm")?
        .1
        .split_whitespace()
        .nth(19)
        .ok_or("missing start time")?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    assert_eq!(identity, format!("{pid} {ticks} {boot}"));
    let probe = format!(
        r#"kill() {{ if [ "$1" = -KILL ]; then echo attempted; else command kill "$@"; fi; }}; {}"#,
        probe_command(dir, true)
    );
    assert_eq!(shell_output("sh", &probe).await?, "attempted\nalive\n");
    for invalid in [
        format!("{pid} {ticks} wrong-boot\n"),
        format!("{pid} {ticks}0 {boot}"),
        format!("{pid} "),
    ] {
        fs::write(&path, invalid)?;
        assert_eq!(shell_output("sh", &probe).await?, "unverified\n");
    }
    fs::write(&path, identity)?;
    shell_output("sh", &probe_command(dir, true)).await?;
    Ok(())
}

#[tokio::test]
async fn disk_probe_uses_the_recorded_path_without_falling_back() -> Result<(), Box<dyn Error>> {
    let dir = shell_output("sh", "mktemp -d").await?;
    let dir = dir.trim();
    let workspace = format!("{dir}/work 'tree\n");
    fs::create_dir(&workspace)?;
    fs::write(format!("{dir}/cwd"), format!("{workspace}\n"))?;
    let command = free_space_command(dir);
    let output = shell_output("sh", &command).await?;
    assert_eq!(output.lines().next().unwrap().trim(), "Avail");
    assert!(output.lines().nth(1).unwrap().trim().parse::<u64>().is_ok());
    fs::remove_dir(workspace)?;
    let output = timeout(WAIT, Command::new("sh").args(["-c", &command]).output()).await??;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    fs::remove_dir_all(dir)?;
    Ok(())
}
