use std::path::PathBuf;
use std::time::Duration;

use runtime_process::{ProcessRuntime, ProcessSpawnSpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::AgentCliHost;

fn spec(program: impl Into<PathBuf>, args: &[&str], cwd: &std::path::Path) -> ProcessSpawnSpec {
    ProcessSpawnSpec {
        program: program.into(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: Vec::new(),
        env_remove: Vec::new(),
        clear_env: false,
        cwd: Some(cwd.to_path_buf()),
        capture_stderr: false,
    }
}

#[tokio::test]
async fn spawn_streams_stdin_stdout_and_kills_on_forced_kill_with_blocked_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();

    let mut cat = host.spawn(spec("cat", &[], dir.path())).await.unwrap();
    cat.stdin.write_all(b"hello\n").await.unwrap();
    drop(cat.stdin);
    let mut out = String::new();
    cat.stdout.read_to_string(&mut out).await.unwrap();
    assert_eq!(out, "hello\n");

    let mut sleeper = host
        .spawn(spec("sleep", &["30"], dir.path()))
        .await
        .unwrap();
    let guard = sleeper.guard.clone();
    let writer = tokio::spawn(async move {
        let buf = vec![b'x'; 2 * 1024 * 1024];
        sleeper.stdin.write_all(&buf).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    tokio::time::timeout(Duration::from_secs(2), guard.kill())
        .await
        .expect("forced kill must not wait on blocked stdin")
        .unwrap();
    let write_res = tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .unwrap()
        .unwrap();
    assert!(write_res.is_err());
}

#[tokio::test]
async fn kill_unblocks_pending_wait() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let sleeper = host
        .spawn(spec("sleep", &["30"], dir.path()))
        .await
        .unwrap();
    let guard_wait = sleeper.guard.clone();
    let guard_kill = sleeper.guard.clone();

    let waiter = tokio::spawn(async move { guard_wait.wait().await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    tokio::time::timeout(Duration::from_secs(2), guard_kill.kill())
        .await
        .expect("kill must not block on pending wait")
        .unwrap();
    let exited_ok = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("pending wait must finish after kill")
        .unwrap()
        .unwrap();
    assert!(!exited_ok);
}

#[tokio::test]
async fn capture_stderr_streams_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let mut spawn_spec = spec("sh", &["-c", "echo err >&2"], dir.path());
    spawn_spec.capture_stderr = true;
    let proc = host.spawn(spawn_spec).await.unwrap();
    let mut stderr = proc.stderr.expect("stderr should be captured");
    let mut err_out = String::new();
    stderr.read_to_string(&mut err_out).await.unwrap();
    assert_eq!(err_out, "err\n");
    assert!(proc.guard.wait().await.unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_preserves_trailing_space_in_program_path() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("echo-ok ");
    std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let host = AgentCliHost::new();
    let mut proc = host.spawn(spec(&script, &[], dir.path())).await.unwrap();
    let mut out = String::new();
    proc.stdout.read_to_string(&mut out).await.unwrap();
    assert_eq!(out, "ok\n");
    assert!(proc.guard.wait().await.unwrap());
}

#[tokio::test]
async fn dropping_last_guard_kills_child_while_pipes_open() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let mut sleeper = host
        .spawn(spec("sleep", &["30"], dir.path()))
        .await
        .unwrap();
    let _stdin = sleeper.stdin;
    drop(sleeper.guard);

    let mut out = String::new();
    let read = tokio::time::timeout(Duration::from_secs(2), sleeper.stdout.read_to_string(&mut out))
        .await
        .expect("dropping the last guard must kill the child and close stdout")
        .unwrap();
    assert_eq!(read, 0);
}
