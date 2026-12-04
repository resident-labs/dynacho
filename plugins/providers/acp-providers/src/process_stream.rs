use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime_process::{
    DEFAULT_READ_MAX_BYTES, DEFAULT_READ_WAIT_MS, METHOD_PROCESS_CLOSE, METHOD_PROCESS_READ,
    METHOD_PROCESS_SPAWN, METHOD_PROCESS_WRITE, ProcessCloseReq, ProcessReadReq, ProcessReadRes,
    ProcessSpawnReq, ProcessSpawnRes, ProcessWriteReq,
};
use tokio::io::{AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;

use crate::host::{Host, HostError, HostFuture, call_json, call_void};
use crate::manifest::CLI_RUNTIME_SERVICE;
use crate::vendor::VendorLaunchSpec;

const DUPLEX_BUF_BYTES: usize = 64 * 1024;

struct ProcessShared {
    host: Arc<dyn Host>,
    process_id: String,
    failed: AtomicBool,
    close_sent: AtomicBool,
}

impl ProcessShared {
    fn is_failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    fn mark_failed(&self) {
        self.failed.store(true, Ordering::SeqCst);
    }

    async fn close_once(&self) {
        self.mark_failed();
        if self.close_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        let req = ProcessCloseReq {
            process_id: self.process_id.clone(),
            force: true,
        };
        let _ = call_void(&*self.host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_CLOSE, &req).await;
    }
}

pub(crate) struct ProcessHandle {
    shared: Option<Arc<ProcessShared>>,
    reader_task: Option<JoinHandle<()>>,
}

impl ProcessHandle {
    pub(crate) async fn close(mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(shared) = self.shared.take() {
            shared.close_once().await;
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        let Some(shared) = self.shared.take() else {
            return;
        };
        shared.mark_failed();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                shared.close_once().await;
            });
        }
    }
}

pub(crate) struct RuntimeStdin {
    shared: Arc<ProcessShared>,
    pending: Vec<u8>,
    in_flight: Option<HostFuture<'static, Result<(), HostError>>>,
}

impl RuntimeStdin {
    fn new(shared: Arc<ProcessShared>) -> Self {
        Self {
            shared,
            pending: Vec::new(),
            in_flight: None,
        }
    }

    fn poll_in_flight(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(fut) = self.in_flight.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                self.in_flight = None;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => {
                self.in_flight = None;
                self.shared.mark_failed();
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, err.message)))
            }
        }
    }

    fn start_write(&mut self, bytes: Vec<u8>, eof: bool) {
        let shared = Arc::clone(&self.shared);
        self.in_flight = Some(Box::pin(async move {
            let req = ProcessWriteReq {
                process_id: shared.process_id.clone(),
                data_base64: if bytes.is_empty() {
                    String::new()
                } else {
                    STANDARD.encode(&bytes)
                },
                eof,
            };
            call_void(&*shared.host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_WRITE, &req).await
        }));
    }
}

impl AsyncWrite for RuntimeStdin {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Poll::Pending = self.poll_in_flight(cx)? {
            return Poll::Pending;
        }
        if self.shared.is_failed() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "runtime process stream is closed",
            )));
        }
        self.pending.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Poll::Pending = self.poll_in_flight(cx)? {
            return Poll::Pending;
        }
        if self.shared.is_failed() {
            self.pending.clear();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "runtime process stream is closed",
            )));
        }
        if self.pending.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let bytes = std::mem::take(&mut self.pending);
        self.start_write(bytes, false);
        self.poll_in_flight(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Poll::Pending = self.poll_in_flight(cx)? {
            return Poll::Pending;
        }
        if self.shared.is_failed() {
            self.pending.clear();
            return Poll::Ready(Ok(()));
        }
        let bytes = std::mem::take(&mut self.pending);
        self.start_write(bytes, true);
        let outcome = self.poll_in_flight(cx);
        if matches!(outcome, Poll::Ready(_)) {
            self.shared.mark_failed();
        }
        outcome
    }
}

pub(crate) async fn spawn_via_runtime(
    host: Arc<dyn Host>,
    spec: &VendorLaunchSpec,
    cwd: &Path,
) -> Result<(DuplexStream, RuntimeStdin, ProcessHandle), HostError> {
    let req = ProcessSpawnReq {
        program: spec.program.clone(),
        args: spec.args.clone(),
        env: spec.env.clone(),
        clear_env: spec.clear_env,
        cwd: Some(cwd.to_string_lossy().into_owned()),
    };
    let spawned: ProcessSpawnRes =
        call_json(&*host, CLI_RUNTIME_SERVICE, METHOD_PROCESS_SPAWN, &req).await?;
    let shared = Arc::new(ProcessShared {
        host,
        process_id: spawned.process_id,
        failed: AtomicBool::new(false),
        close_sent: AtomicBool::new(false),
    });
    let (client_read, bridge_write) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    let reader_task = spawn_reader_bridge(Arc::clone(&shared), bridge_write);
    let writer = RuntimeStdin::new(Arc::clone(&shared));
    let handle = ProcessHandle {
        shared: Some(shared),
        reader_task: Some(reader_task),
    };
    Ok((client_read, writer, handle))
}

fn spawn_reader_bridge(shared: Arc<ProcessShared>, mut sink: DuplexStream) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut clean_eof = false;
        loop {
            let req = ProcessReadReq {
                process_id: shared.process_id.clone(),
                max_bytes: DEFAULT_READ_MAX_BYTES,
                wait_ms: DEFAULT_READ_WAIT_MS,
            };
            let Ok(res) = call_json::<_, _, ProcessReadRes>(
                &*shared.host,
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
                clean_eof = true;
                break;
            }
        }
        shared.mark_failed();
        let _ = sink.shutdown().await;
        if !clean_eof {
            shared.close_once().await;
        }
    })
}
