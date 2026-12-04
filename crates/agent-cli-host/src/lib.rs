#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runtime_process::{
    MAX_READ_MAX_BYTES, MAX_READ_WAIT_MS, ProcessCloseReq, ProcessError, ProcessFuture,
    ProcessReadReq, ProcessReadRes, ProcessRuntime, ProcessSpawnReq, ProcessSpawnRes,
    ProcessWriteReq,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;

#[cfg(test)]
mod tests;

const PROCESS_ID_BYTES: usize = 16;
const STDOUT_CHUNK_BYTES: usize = 16 * 1024;
const STDOUT_CHANNEL_SLOTS: usize = 16;
const EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

struct ReaderState {
    rx: mpsc::Receiver<Vec<u8>>,
    leftover: Vec<u8>,
}

struct ManagedProcess {
    id: String,
    stdin: AsyncMutex<Option<ChildStdin>>,
    reader: AsyncMutex<ReaderState>,
    child: AsyncMutex<Option<Child>>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
pub struct AgentCliHost {
    processes: Mutex<HashMap<String, Arc<ManagedProcess>>>,
}

impl AgentCliHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn_process(&self, req: ProcessSpawnReq) -> Result<ProcessSpawnRes, ProcessError> {
        let program = req.program.trim();
        if program.is_empty() {
            return Err(ProcessError::new("invalid_input", "program is required"));
        }
        let cwd = resolve_cwd(req.cwd.as_deref())?;
        let mut child = spawn_child(program, &req, &cwd)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdout"))?;
        let (tx, rx) = mpsc::channel(STDOUT_CHANNEL_SLOTS);
        let pump_task = spawn_stdout_pump(stdout, tx);
        let process_id = random_hex(PROCESS_ID_BYTES)?;
        let entry = Arc::new(ManagedProcess {
            id: process_id.clone(),
            stdin: AsyncMutex::new(Some(stdin)),
            reader: AsyncMutex::new(ReaderState {
                rx,
                leftover: Vec::new(),
            }),
            child: AsyncMutex::new(Some(child)),
            pump_task: Mutex::new(Some(pump_task)),
        });
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(process_id.clone(), entry);
        Ok(ProcessSpawnRes { process_id })
    }

    pub async fn write_process(&self, req: ProcessWriteReq) -> Result<(), ProcessError> {
        let proc = self.lookup(&req.process_id)?;
        let mut guard = proc.stdin.lock().await;
        if !req.data.is_empty() {
            let stdin = guard
                .as_mut()
                .ok_or_else(|| ProcessError::new("stdin_closed", "process stdin is closed"))?;
            if let Err(err) = stdin.write_all(&req.data).await {
                *guard = None;
                return Err(ProcessError::new("process_write", err.to_string()));
            }
            if let Err(err) = stdin.flush().await {
                *guard = None;
                return Err(ProcessError::new("process_write", err.to_string()));
            }
        }
        if req.eof {
            *guard = None;
        }
        Ok(())
    }

    pub async fn read_process(&self, req: ProcessReadReq) -> Result<ProcessReadRes, ProcessError> {
        let proc = self.lookup(&req.process_id)?;
        let max_bytes = req.max_bytes.clamp(1, MAX_READ_MAX_BYTES);
        let wait_ms = req.wait_ms.min(MAX_READ_WAIT_MS);
        let mut reader = proc.reader.lock().await;
        let mut out = drain_leftover(&mut reader.leftover, max_bytes);
        if out.is_empty() {
            match await_next_chunk(&mut reader.rx, wait_ms).await {
                ChunkOutcome::Data(chunk) => {
                    append_capped(&mut out, &mut reader.leftover, chunk, max_bytes);
                }
                ChunkOutcome::Timeout => {
                    return Ok(ProcessReadRes {
                        stream: "stdout".to_owned(),
                        data: Vec::new(),
                        eof: false,
                        exit_code: None,
                    });
                }
                ChunkOutcome::Eof => {
                    drop(reader);
                    let exit_code = self.finish_process(&proc).await;
                    return Ok(ProcessReadRes {
                        stream: "stdout".to_owned(),
                        data: Vec::new(),
                        eof: true,
                        exit_code,
                    });
                }
            }
        }
        drain_ready_chunks(&mut reader, &mut out, max_bytes);
        Ok(ProcessReadRes {
            stream: "stdout".to_owned(),
            data: out,
            eof: false,
            exit_code: None,
        })
    }

    pub async fn close_process(&self, req: ProcessCloseReq) -> Result<(), ProcessError> {
        let proc = self.take_handle(&req.process_id)?;
        terminate_process(&proc, req.force).await;
        Ok(())
    }

    pub async fn close_all_processes(&self) {
        let drained: Vec<Arc<ManagedProcess>> = {
            let mut guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, proc)| proc).collect()
        };
        for proc in drained {
            terminate_process(&proc, true).await;
        }
    }

    fn lookup(&self, process_id: &str) -> Result<Arc<ManagedProcess>, ProcessError> {
        let guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
        let found = guard
            .get(process_id)
            .filter(|proc| constant_time_eq(proc.id.as_bytes(), process_id.as_bytes()))
            .cloned();
        found.ok_or_else(|| ProcessError::new("process_not_found", "unknown process handle"))
    }

    fn take_handle(&self, process_id: &str) -> Result<Arc<ManagedProcess>, ProcessError> {
        let mut guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
        let matches = guard
            .get(process_id)
            .is_some_and(|proc| constant_time_eq(proc.id.as_bytes(), process_id.as_bytes()));
        if !matches {
            return Err(ProcessError::new("process_not_found", "unknown process handle"));
        }
        guard
            .remove(process_id)
            .ok_or_else(|| ProcessError::new("process_not_found", "unknown process handle"))
    }

    async fn finish_process(&self, proc: &ManagedProcess) -> Option<i32> {
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&proc.id);
        let mut child_guard = proc.child.lock().await;
        let child = child_guard.as_mut()?;
        match tokio::time::timeout(EXIT_WAIT_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => {
                *child_guard = None;
                status.code()
            }
            _ => None,
        }
    }
}

impl ProcessRuntime for AgentCliHost {
    fn spawn(&self, req: ProcessSpawnReq) -> ProcessFuture<'_, Result<ProcessSpawnRes, ProcessError>> {
        let result = self.spawn_process(req);
        Box::pin(async move { result })
    }

    fn write(&self, req: ProcessWriteReq) -> ProcessFuture<'_, Result<(), ProcessError>> {
        Box::pin(self.write_process(req))
    }

    fn read(&self, req: ProcessReadReq) -> ProcessFuture<'_, Result<ProcessReadRes, ProcessError>> {
        Box::pin(self.read_process(req))
    }

    fn close(&self, req: ProcessCloseReq) -> ProcessFuture<'_, Result<(), ProcessError>> {
        Box::pin(self.close_process(req))
    }

    fn close_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(self.close_all_processes())
    }
}

enum ChunkOutcome {
    Data(Vec<u8>),
    Timeout,
    Eof,
}

async fn await_next_chunk(rx: &mut mpsc::Receiver<Vec<u8>>, wait_ms: u64) -> ChunkOutcome {
    if wait_ms == 0 {
        return match rx.try_recv() {
            Ok(chunk) => ChunkOutcome::Data(chunk),
            Err(mpsc::error::TryRecvError::Empty) => ChunkOutcome::Timeout,
            Err(mpsc::error::TryRecvError::Disconnected) => ChunkOutcome::Eof,
        };
    }
    match tokio::time::timeout(Duration::from_millis(wait_ms), rx.recv()).await {
        Ok(Some(chunk)) => ChunkOutcome::Data(chunk),
        Ok(None) => ChunkOutcome::Eof,
        Err(_) => ChunkOutcome::Timeout,
    }
}

fn drain_leftover(leftover: &mut Vec<u8>, max_bytes: usize) -> Vec<u8> {
    if leftover.is_empty() {
        return Vec::new();
    }
    if leftover.len() <= max_bytes {
        return std::mem::take(leftover);
    }
    let tail = leftover.split_off(max_bytes);
    std::mem::replace(leftover, tail)
}

fn append_capped(out: &mut Vec<u8>, leftover: &mut Vec<u8>, chunk: Vec<u8>, max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(out.len());
    if chunk.len() <= remaining {
        out.extend_from_slice(&chunk);
    } else {
        out.extend_from_slice(&chunk[..remaining]);
        leftover.extend_from_slice(&chunk[remaining..]);
    }
}

fn drain_ready_chunks(reader: &mut ReaderState, out: &mut Vec<u8>, max_bytes: usize) {
    while out.len() < max_bytes {
        match reader.rx.try_recv() {
            Ok(chunk) => append_capped(out, &mut reader.leftover, chunk, max_bytes),
            Err(_) => break,
        }
    }
}

fn spawn_stdout_pump(mut stdout: ChildStdout, tx: mpsc::Sender<Vec<u8>>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; STDOUT_CHUNK_BYTES];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

async fn terminate_process(proc: &ManagedProcess, force: bool) {
    if let Some(task) = proc
        .pump_task
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        task.abort();
    }
    if !force && let Ok(mut stdin_guard) = proc.stdin.try_lock() {
        *stdin_guard = None;
    }
    let mut child_guard = proc.child.lock().await;
    if let Some(child) = child_guard.as_mut() {
        if force {
            let _ = child.kill().await;
        }
        let _ = tokio::time::timeout(EXIT_WAIT_TIMEOUT, child.wait()).await;
        *child_guard = None;
    }
    if let Ok(mut stdin_guard) = proc.stdin.try_lock() {
        *stdin_guard = None;
    }
}

fn spawn_child(program: &str, req: &ProcessSpawnReq, cwd: &Path) -> Result<Child, ProcessError> {
    let mut cmd = Command::new(program);
    cmd.args(&req.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if req.clear_env {
        cmd.env_clear();
    }
    for (key, value) in &req.env {
        cmd.env(key, value);
    }
    cmd.spawn()
        .map_err(|err| ProcessError::new("process_spawn", err.to_string()))
}

fn resolve_cwd(cwd: Option<&str>) -> Result<PathBuf, ProcessError> {
    match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => {
            let path = PathBuf::from(dir);
            fs::create_dir_all(&path)
                .map_err(|err| ProcessError::new("fs_error", err.to_string()))?;
            Ok(path)
        }
        None => std::env::current_dir()
            .map_err(|err| ProcessError::new("fs_error", err.to_string())),
    }
}

fn random_hex(bytes_len: usize) -> Result<String, ProcessError> {
    let mut buf = vec![0u8; bytes_len];
    getrandom::fill(&mut buf).map_err(|err| ProcessError::new("entropy", err.to_string()))?;
    let mut out = String::with_capacity(bytes_len * 2);
    for byte in buf {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
