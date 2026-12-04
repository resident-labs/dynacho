use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime_process::{
    DEFAULT_READ_MAX_BYTES, DEFAULT_READ_WAIT_MS, METHOD_PROCESS_CLOSE, METHOD_PROCESS_READ,
    METHOD_PROCESS_SPAWN, METHOD_PROCESS_WRITE, ProcessCloseReq, ProcessReadReq, ProcessReadRes,
    ProcessSpawnReq, ProcessSpawnRes, ProcessWriteReq,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{CLI_RUNTIME_SERVICE, ID};
use crate::vendor::VendorLaunchSpec;

const DUPLEX_BUF_BYTES: usize = 64 * 1024;
const WRITE_CHUNK_BYTES: usize = 16 * 1024;

struct ProcessHandleInner {
    host: Arc<dyn Host>,
    process_id: String,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

pub(crate) struct ProcessHandle {
    inner: Option<ProcessHandleInner>,
}

impl ProcessHandle {
    pub(crate) async fn close(mut self) {
        if let Some(inner) = self.inner.take() {
            inner.reader_task.abort();
            inner.writer_task.abort();
            close_remote(&*inner.host, inner.process_id).await;
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        inner.reader_task.abort();
        inner.writer_task.abort();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                close_remote(&*inner.host, inner.process_id).await;
            });
        }
    }
}

async fn close_remote(host: &dyn Host, process_id: String) {
    let req = ProcessCloseReq {
        process_id,
        owner: ID.to_owned(),
        force: true,
    };
    let _ = call_void(host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_CLOSE, &req).await;
}

pub(crate) async fn spawn_via_runtime(
    host: Arc<dyn Host>,
    spec: &VendorLaunchSpec,
    cwd: &Path,
) -> Result<(DuplexStream, DuplexStream, ProcessHandle), HostError> {
    let req = ProcessSpawnReq {
        owner: ID.to_owned(),
        program: spec.program.clone(),
        args: spec.args.clone(),
        env: spec.env.clone(),
        clear_env: spec.clear_env,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        stage_files: Vec::new(),
    };
    let spawned: ProcessSpawnRes =
        call_json(&*host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_SPAWN, &req).await?;
    let (client_read, bridge_write) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    let (bridge_read, client_write) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    let reader_task = spawn_reader_bridge(
        Arc::clone(&host),
        spawned.process_id.clone(),
        bridge_write,
    );
    let writer_task = spawn_writer_bridge(
        Arc::clone(&host),
        spawned.process_id.clone(),
        bridge_read,
    );
    let handle = ProcessHandle {
        inner: Some(ProcessHandleInner {
            host,
            process_id: spawned.process_id,
            reader_task,
            writer_task,
        }),
    };
    Ok((client_read, client_write, handle))
}

fn spawn_reader_bridge(
    host: Arc<dyn Host>,
    process_id: String,
    mut sink: DuplexStream,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let req = ProcessReadReq {
                process_id: process_id.clone(),
                owner: ID.to_owned(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: DEFAULT_READ_WAIT_MS,
            };
            let Ok(res) = call_json::<_, _, ProcessReadRes>(
                &*host,
                CLI_RUNTIME_SERVICE,
                METHOD_PROCESS_READ,
                &req,
            )
            .await
            else {
                break;
            };
            if !res.data_base64.is_empty() {
                let Ok(bytes) = STANDARD.decode(&res.data_base64) else {
                    break;
                };
                if sink.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            if res.eof {
                break;
            }
        }
        let _ = sink.shutdown().await;
    })
}

fn spawn_writer_bridge(
    host: Arc<dyn Host>,
    process_id: String,
    mut source: DuplexStream,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; WRITE_CHUNK_BYTES];
        loop {
            match source.read(&mut buf).await {
                Ok(0) => {
                    let req = ProcessWriteReq {
                        process_id: process_id.clone(),
                        owner: ID.to_owned(),
                        data_base64: String::new(),
                        eof: true,
                    };
                    let _ =
                        call_void(&*host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_WRITE, &req).await;
                    break;
                }
                Ok(n) => {
                    let req = ProcessWriteReq {
                        process_id: process_id.clone(),
                        owner: ID.to_owned(),
                        data_base64: STANDARD.encode(&buf[..n]),
                        eof: false,
                    };
                    if call_void(&*host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_WRITE, &req)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
}
