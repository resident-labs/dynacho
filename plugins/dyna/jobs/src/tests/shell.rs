use std::error::Error;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::shell::{free_space_command, probe_command, start_command};

const WAIT: Duration = Duration::from_secs(5);

async fn shell_output(shell: &str, command: &str) -> Result<String, Box<dyn Error>> {
    let mut process = Command::new(shell);
    process.args(["-c", command]).kill_on_drop(true);
    let out = timeout(WAIT, process.output()).await??;
    assert!(out.status.success(), "{shell}: {command}: {:?}", out.stderr);
    Ok(String::from_utf8(out.stdout)?)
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
