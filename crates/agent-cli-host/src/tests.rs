use std::sync::Arc;
use std::time::{Duration, Instant};

use runtime_process::{
    DEFAULT_READ_MAX_BYTES, ProcessCloseReq, ProcessReadReq, ProcessRuntime, ProcessSpawnReq,
    ProcessWriteReq,
};

use crate::AgentCliHost;

fn spawn_req(program: &str, args: &[&str], cwd: &std::path::Path) -> ProcessSpawnReq {
    ProcessSpawnReq {
        program: program.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: Vec::new(),
        clear_env: false,
        cwd: Some(cwd.to_string_lossy().into_owned()),
    }
}

#[tokio::test]
async fn spawn_write_read_eof_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let spawned = host.spawn(spawn_req("cat", &[], dir.path())).await.unwrap();
    assert_eq!(spawned.process_id.len(), 32);
    assert!(spawned.process_id.chars().all(|c| c.is_ascii_hexdigit()));

    host.write(ProcessWriteReq {
        process_id: spawned.process_id.clone(),
        data: b"hello world\n".to_vec(),
        eof: true,
    })
    .await
    .unwrap();

    let mut collected = Vec::new();
    let exit_code;
    loop {
        let res = host
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        collected.extend_from_slice(&res.data);
        if res.eof {
            exit_code = res.exit_code;
            break;
        }
    }
    assert_eq!(String::from_utf8(collected).unwrap(), "hello world\n");
    assert_eq!(exit_code, Some(0));
}

#[tokio::test]
async fn unknown_handle_rejected_across_operations() {
    let host = AgentCliHost::new();
    let fake = "00000000000000000000000000000000".to_owned();
    assert_eq!(
        host.read(ProcessReadReq {
            process_id: fake.clone(),
            max_bytes: 1024,
            wait_ms: 10,
        })
        .await
        .unwrap_err()
        .code,
        "process_not_found"
    );
    assert_eq!(
        host.write(ProcessWriteReq {
            process_id: fake.clone(),
            data: b"x".to_vec(),
            eof: false,
        })
        .await
        .unwrap_err()
        .code,
        "process_not_found"
    );
    assert_eq!(
        host.close(ProcessCloseReq {
            process_id: fake,
            force: true,
        })
        .await
        .unwrap_err()
        .code,
        "process_not_found"
    );
}

#[tokio::test]
async fn force_close_kills_process_without_waiting_on_blocked_stdin_write() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(AgentCliHost::new());
    let spawned = host
        .spawn(spawn_req("sleep", &["30"], dir.path()))
        .await
        .unwrap();

    let big_payload = vec![b'x'; 2 * 1024 * 1024];
    let write_host = Arc::clone(&host);
    let write_pid = spawned.process_id.clone();
    let writer = tokio::spawn(async move {
        write_host
            .write(ProcessWriteReq {
                process_id: write_pid,
                data: big_payload,
                eof: false,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let close_res = tokio::time::timeout(
        Duration::from_secs(2),
        host.close(ProcessCloseReq {
            process_id: spawned.process_id,
            force: true,
        }),
    )
    .await;
    assert!(close_res.is_ok(), "force close must not block on stdin write");
    close_res.unwrap().unwrap();
    let write_outcome = tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .unwrap()
        .unwrap();
    assert!(write_outcome.is_err());
}

#[tokio::test]
async fn throughput_ten_thousand_lines_over_pull_stream() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let script = r#"i=0; while [ $i -lt 10000 ]; do printf '{"jsonrpc":"2.0","method":"session/update","params":{"seq":%d,"text":"chunk-payload-0123456789"}}\n' "$i"; i=$((i+1)); done"#;
    let started = Instant::now();
    let spawned = host
        .spawn(spawn_req("sh", &["-c", script], dir.path()))
        .await
        .unwrap();

    let mut collected = Vec::new();
    let mut reads = 0usize;
    loop {
        let res = host
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        reads += 1;
        collected.extend_from_slice(&res.data);
        if res.eof {
            assert_eq!(res.exit_code, Some(0));
            break;
        }
    }
    let elapsed = started.elapsed();
    let text = String::from_utf8(collected).unwrap();
    assert_eq!(text.lines().count(), 10_000);
    assert!(
        elapsed < Duration::from_secs(10),
        "10k lines took too long: {elapsed:?} across {reads} pulls"
    );
    eprintln!(
        "agent-cli-host 10k-line pull throughput: {} bytes in {:?} ({} pulls)",
        text.len(),
        elapsed,
        reads
    );
}

#[tokio::test]
async fn bounded_buffer_backpressures_fast_writer_without_data_loss() {
    let dir = tempfile::tempdir().unwrap();
    let host = AgentCliHost::new();
    let script = r#"i=0; while [ $i -lt 512 ]; do printf '%01024d\n' "$i"; i=$((i+1)); done"#;
    let spawned = host
        .spawn(spawn_req("sh", &["-c", script], dir.path()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut total = 0usize;
    loop {
        let res = host
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                max_bytes: 16 * 1024,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        total += res.data.len();
        if res.eof {
            assert_eq!(res.exit_code, Some(0));
            break;
        }
    }
    assert_eq!(total, 512 * 1025);
}
