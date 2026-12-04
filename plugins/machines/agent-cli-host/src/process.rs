use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime_process::{
    MAX_READ_MAX_BYTES, MAX_READ_WAIT_MS, ProcessCloseReq, ProcessReadReq, ProcessReadRes,
    ProcessSpawnReq, ProcessSpawnRes, ProcessWriteReq, StagedFile,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;

const PROCESS_ID_BYTES: usize = 16;
const STDOUT_CHUNK_BYTES: usize = 16 * 1024;
const STDOUT_CHANNEL_SLOTS: usize = 16;
const EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessError {
    pub code: String,
    pub message: String,
}

impl ProcessError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

struct ReaderState {
    rx: mpsc::Receiver<Vec<u8>>,
    leftover: Vec<u8>,
}

struct ManagedProcess {
    id: String,
    owner: String,
    stdin: AsyncMutex<Option<ChildStdin>>,
    reader: AsyncMutex<ReaderState>,
    child: AsyncMutex<Option<Child>>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
pub struct ProcessManager {
    processes: Mutex<HashMap<String, Arc<ManagedProcess>>>,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn(&self, req: ProcessSpawnReq) -> Result<ProcessSpawnRes, ProcessError> {
        let owner = validate_owner(&req.owner)?;
        let program = req.program.trim();
        if program.is_empty() {
            return Err(ProcessError::new("invalid_input", "program is required"));
        }
        let cwd = resolve_cwd(req.cwd.as_deref())?;
        stage_files(&cwd, &req.stage_files)?;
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
            owner: owner.to_owned(),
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

    pub async fn write(&self, req: ProcessWriteReq) -> Result<(), ProcessError> {
        let proc = self.lookup(&req.process_id, &req.owner)?;
        let bytes = decode_base64(&req.data_base64)?;
        let mut guard = proc.stdin.lock().await;
        if !bytes.is_empty() {
            let stdin = guard
                .as_mut()
                .ok_or_else(|| ProcessError::new("stdin_closed", "process stdin is closed"))?;
            stdin
                .write_all(&bytes)
                .await
                .map_err(|err| ProcessError::new("process_write", err.to_string()))?;
            stdin
                .flush()
                .await
                .map_err(|err| ProcessError::new("process_write", err.to_string()))?;
        }
        if req.eof {
            *guard = None;
        }
        Ok(())
    }

    pub async fn read(&self, req: ProcessReadReq) -> Result<ProcessReadRes, ProcessError> {
        let proc = self.lookup(&req.process_id, &req.owner)?;
        let max_bytes = req.max_bytes.clamp(1, MAX_READ_MAX_BYTES);
        let wait_ms = req.wait_ms.min(MAX_READ_WAIT_MS);
        let mut reader = proc.reader.lock().await;
        let mut out = drain_leftover(&mut reader.leftover, max_bytes);
        if out.is_empty() {
            match await_next_chunk(&mut reader.rx, wait_ms).await {
                ChunkOutcome::Data(chunk) => append_capped(&mut out, &mut reader.leftover, chunk, max_bytes),
                ChunkOutcome::Timeout => {
                    return Ok(ProcessReadRes {
                        stream: "stdout".to_owned(),
                        data_base64: String::new(),
                        eof: false,
                        exit_code: None,
                    });
                }
                ChunkOutcome::Eof => {
                    drop(reader);
                    let exit_code = self.finish_process(&proc).await;
                    return Ok(ProcessReadRes {
                        stream: "stdout".to_owned(),
                        data_base64: String::new(),
                        eof: true,
                        exit_code,
                    });
                }
            }
        }
        drain_ready_chunks(&mut reader, &mut out, max_bytes);
        Ok(ProcessReadRes {
            stream: "stdout".to_owned(),
            data_base64: STANDARD.encode(&out),
            eof: false,
            exit_code: None,
        })
    }

    pub async fn close(&self, req: ProcessCloseReq) -> Result<(), ProcessError> {
        let proc = self.take_owned(&req.process_id, &req.owner)?;
        terminate_process(&proc, req.force).await;
        Ok(())
    }

    pub async fn close_all(&self) {
        let drained: Vec<Arc<ManagedProcess>> = {
            let mut guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, proc)| proc).collect()
        };
        for proc in drained {
            terminate_process(&proc, true).await;
        }
    }

    fn lookup(&self, process_id: &str, owner: &str) -> Result<Arc<ManagedProcess>, ProcessError> {
        let guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
        let found = guard
            .get(process_id)
            .filter(|proc| {
                constant_time_eq(proc.id.as_bytes(), process_id.as_bytes())
                    && constant_time_eq(proc.owner.as_bytes(), owner.as_bytes())
            })
            .cloned();
        found.ok_or_else(|| ProcessError::new("process_not_found", "unknown process handle"))
    }

    fn take_owned(&self, process_id: &str, owner: &str) -> Result<Arc<ManagedProcess>, ProcessError> {
        let mut guard = self.processes.lock().unwrap_or_else(|e| e.into_inner());
        let matches = guard.get(process_id).is_some_and(|proc| {
            constant_time_eq(proc.id.as_bytes(), process_id.as_bytes())
                && constant_time_eq(proc.owner.as_bytes(), owner.as_bytes())
        });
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
    *proc.stdin.lock().await = None;
    if let Some(task) = proc
        .pump_task
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        task.abort();
    }
    let mut child_guard = proc.child.lock().await;
    if let Some(child) = child_guard.as_mut() {
        if force {
            let _ = child.kill().await;
        }
        let _ = tokio::time::timeout(EXIT_WAIT_TIMEOUT, child.wait()).await;
        *child_guard = None;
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

fn validate_owner(owner: &str) -> Result<&str, ProcessError> {
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        return Err(ProcessError::new("invalid_input", "owner is required"));
    }
    Ok(trimmed)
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

fn stage_files(base: &Path, files: &[StagedFile]) -> Result<(), ProcessError> {
    for file in files {
        let rel = validate_rel_path(&file.rel_path)?;
        let target = base.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| ProcessError::new("fs_error", err.to_string()))?;
        }
        write_atomic(&target, file.content.as_bytes(), file.mode)?;
    }
    Ok(())
}

fn validate_rel_path(raw: &str) -> Result<&Path, ProcessError> {
    let path = Path::new(raw);
    if raw.trim().is_empty() || path.is_absolute() {
        return Err(ProcessError::new(
            "invalid_input",
            "staged file path must be relative",
        ));
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(ProcessError::new(
                "invalid_input",
                "staged file path cannot traverse directories",
            ));
        }
    }
    Ok(path)
}

fn write_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), ProcessError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-{}", random_hex(6)?));
    fs::write(&tmp, bytes).map_err(|err| ProcessError::new("fs_error", err.to_string()))?;
    #[cfg(unix)]
    if let Some(bits) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(bits));
    }
    #[cfg(not(unix))]
    let _ = mode;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(ProcessError::new("fs_error", err.to_string()));
    }
    Ok(())
}

fn decode_base64(encoded: &str) -> Result<Vec<u8>, ProcessError> {
    if encoded.is_empty() {
        return Ok(Vec::new());
    }
    STANDARD
        .decode(encoded)
        .map_err(|err| ProcessError::new("invalid_input", format!("invalid base64: {err}")))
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
