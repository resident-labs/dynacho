use std::time::Duration;

use runtime_process::{ProcessRuntime, ProcessSpawnSpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::AgentCliHost;

fn spec(program: &str, args: &[&str], cwd: &std::path::Path) -> ProcessSpawnSpec {
    ProcessSpawnSpec {
        program: program.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: Vec::new(),
        clear_env: false,
        cwd: cwd.to_path_buf(),
    }
}

#[tokio::test]
async fn spawn_streams_stdin_stdout_and_kills_on_forced_kill_with_blocked_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();

    let mut cat = host.spawn(spec("cat", &[], dir.path())).await.unwrap();
    cat.stdin.write_all(b"hello\n").await.unwrap();
    cat.stdin.shutdown().await.unwrap();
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
