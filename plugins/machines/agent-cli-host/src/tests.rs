use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_kernel::{Kernel, Payload};
use runtime_process::{
    AGENT_CLI_RUNTIME_SERVICE, DEFAULT_READ_MAX_BYTES, METHOD_PROCESS_CLOSE, METHOD_PROCESS_READ,
    METHOD_PROCESS_SPAWN, METHOD_PROCESS_WRITE, ProcessCloseReq, ProcessReadReq, ProcessReadRes,
    ProcessSpawnReq, ProcessSpawnRes, ProcessWriteReq, StagedFile,
};

use crate::AgentCliHostNativePlugin;
use crate::process::ProcessManager;

fn spawn_req(owner: &str, program: &str, args: &[&str], cwd: &std::path::Path) -> ProcessSpawnReq {
    ProcessSpawnReq {
        owner: owner.to_owned(),
        program: program.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: Vec::new(),
        clear_env: false,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        stage_files: Vec::new(),
    }
}

#[tokio::test]
async fn spawn_write_read_eof_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ProcessManager::new();
    let spawned = mgr
        .spawn(spawn_req("dyna.acp-agent", "cat", &[], dir.path()))
        .unwrap();
    assert_eq!(spawned.process_id.len(), 32);
    assert!(spawned.process_id.chars().all(|c| c.is_ascii_hexdigit()));

    mgr.write(ProcessWriteReq {
        process_id: spawned.process_id.clone(),
        owner: "dyna.acp-agent".to_owned(),
        data_base64: STANDARD.encode(b"hello world\n"),
        eof: true,
    })
    .await
    .unwrap();

    let mut collected = Vec::new();
    let exit_code;
    loop {
        let res = mgr
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                owner: "dyna.acp-agent".to_owned(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        if !res.data_base64.is_empty() {
            collected.extend_from_slice(&STANDARD.decode(&res.data_base64).unwrap());
        }
        if res.eof {
            exit_code = res.exit_code;
            break;
        }
    }
    assert_eq!(String::from_utf8(collected).unwrap(), "hello world\n");
    assert_eq!(exit_code, Some(0));
}

#[tokio::test]
async fn capability_rejects_wrong_owner_and_unknown_handle_identically() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ProcessManager::new();
    let spawned = mgr
        .spawn(spawn_req("dyna.acp-agent", "cat", &[], dir.path()))
        .unwrap();

    let wrong_owner_read = mgr
        .read(ProcessReadReq {
            process_id: spawned.process_id.clone(),
            owner: "other.plugin".to_owned(),
            max_bytes: 1024,
            wait_ms: 10,
        })
        .await
        .unwrap_err();
    let unknown_read = mgr
        .read(ProcessReadReq {
            process_id: "00000000000000000000000000000000".to_owned(),
            owner: "dyna.acp-agent".to_owned(),
            max_bytes: 1024,
            wait_ms: 10,
        })
        .await
        .unwrap_err();
    assert_eq!(wrong_owner_read, unknown_read);
    assert_eq!(wrong_owner_read.code, "process_not_found");

    let wrong_owner_write = mgr
        .write(ProcessWriteReq {
            process_id: spawned.process_id.clone(),
            owner: "other.plugin".to_owned(),
            data_base64: STANDARD.encode(b"x"),
            eof: false,
        })
        .await
        .unwrap_err();
    assert_eq!(wrong_owner_write.code, "process_not_found");

    let wrong_owner_close = mgr
        .close(ProcessCloseReq {
            process_id: spawned.process_id.clone(),
            owner: "other.plugin".to_owned(),
            force: true,
        })
        .await
        .unwrap_err();
    assert_eq!(wrong_owner_close.code, "process_not_found");

    mgr.close(ProcessCloseReq {
        process_id: spawned.process_id,
        owner: "dyna.acp-agent".to_owned(),
        force: true,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stage_files_writes_atomically_and_rejects_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ProcessManager::new();
    let mut bad = spawn_req("dyna.acp-agent", "true", &[], dir.path());
    bad.stage_files.push(StagedFile {
        rel_path: "../escape.txt".to_owned(),
        content: "nope".to_owned(),
        mode: Some(0o600),
    });
    assert_eq!(mgr.spawn(bad).unwrap_err().code, "invalid_input");

    let mut good = spawn_req("dyna.acp-agent", "cat", &["sub/hello.txt"], dir.path());
    good.stage_files.push(StagedFile {
        rel_path: "sub/hello.txt".to_owned(),
        content: "staged-ok".to_owned(),
        mode: Some(0o600),
    });
    let spawned = mgr.spawn(good).unwrap();
    let mut out = Vec::new();
    loop {
        let res = mgr
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                owner: "dyna.acp-agent".to_owned(),
                max_bytes: 1024,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        if !res.data_base64.is_empty() {
            out.extend_from_slice(&STANDARD.decode(&res.data_base64).unwrap());
        }
        if res.eof {
            assert_eq!(res.exit_code, Some(0));
            break;
        }
    }
    assert_eq!(String::from_utf8(out).unwrap(), "staged-ok");
}

#[tokio::test]
async fn throughput_ten_thousand_lines_over_pull_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = ProcessManager::new();
    let script = r#"i=0; while [ $i -lt 10000 ]; do printf '{"jsonrpc":"2.0","method":"session/update","params":{"seq":%d,"text":"chunk-payload-0123456789"}}\n' "$i"; i=$((i+1)); done"#;
    let started = Instant::now();
    let spawned = mgr
        .spawn(spawn_req("dyna.acp-agent", "sh", &["-c", script], dir.path()))
        .unwrap();

    let mut collected = Vec::new();
    let mut reads = 0usize;
    loop {
        let res = mgr
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                owner: "dyna.acp-agent".to_owned(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        reads += 1;
        if !res.data_base64.is_empty() {
            collected.extend_from_slice(&STANDARD.decode(&res.data_base64).unwrap());
        }
        if res.eof {
            assert_eq!(res.exit_code, Some(0));
            break;
        }
    }
    let elapsed = started.elapsed();
    let text = String::from_utf8(collected).unwrap();
    let line_count = text.lines().count();
    assert_eq!(line_count, 10_000);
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
    let mgr = ProcessManager::new();
    let script = r#"i=0; while [ $i -lt 512 ]; do printf '%01024d\n' "$i"; i=$((i+1)); done"#;
    let spawned = mgr
        .spawn(spawn_req("dyna.acp-agent", "sh", &["-c", script], dir.path()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut total = 0usize;
    loop {
        let res = mgr
            .read(ProcessReadReq {
                process_id: spawned.process_id.clone(),
                owner: "dyna.acp-agent".to_owned(),
                max_bytes: 16 * 1024,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        if !res.data_base64.is_empty() {
            total += STANDARD.decode(&res.data_base64).unwrap().len();
        }
        if res.eof {
            assert_eq!(res.exit_code, Some(0));
            break;
        }
    }
    assert_eq!(total, 512 * 1025);
}

#[tokio::test]
async fn kernel_service_dispatch_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(AgentCliHostNativePlugin::new()), Payload::empty())
        .await
        .unwrap();

    let spawn = spawn_req("dyna.acp-agent", "cat", &[], dir.path());
    let spawned: ProcessSpawnRes = kernel
        .call_service(AGENT_CLI_RUNTIME_SERVICE, METHOD_PROCESS_SPAWN, Payload::json(&spawn).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();

    let write = ProcessWriteReq {
        process_id: spawned.process_id.clone(),
        owner: "dyna.acp-agent".to_owned(),
        data_base64: STANDARD.encode(b"ping\n"),
        eof: false,
    };
    kernel
        .call_service(AGENT_CLI_RUNTIME_SERVICE, METHOD_PROCESS_WRITE, Payload::json(&write).unwrap())
        .await
        .unwrap();

    let read = ProcessReadReq {
        process_id: spawned.process_id.clone(),
        owner: "dyna.acp-agent".to_owned(),
        max_bytes: 1024,
        wait_ms: 5_000,
    };
    let read_res: ProcessReadRes = kernel
        .call_service(AGENT_CLI_RUNTIME_SERVICE, METHOD_PROCESS_READ, Payload::json(&read).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(STANDARD.decode(&read_res.data_base64).unwrap(), b"ping\n");

    let close = ProcessCloseReq {
        process_id: spawned.process_id,
        owner: "dyna.acp-agent".to_owned(),
        force: true,
    };
    kernel
        .call_service(AGENT_CLI_RUNTIME_SERVICE, METHOD_PROCESS_CLOSE, Payload::json(&close).unwrap())
        .await
        .unwrap();
}
