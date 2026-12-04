#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite};

#[cfg(not(target_arch = "wasm32"))]
pub type ProcessFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_arch = "wasm32")]
pub type ProcessFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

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

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProcessError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub clear_env: bool,
    pub cwd: Option<PathBuf>,
    pub capture_stderr: bool,
}

pub trait ProcessGuard: Send + Sync {
    fn kill(&self) -> ProcessFuture<'_, io::Result<()>>;
    fn wait(&self) -> ProcessFuture<'_, io::Result<bool>>;
}

pub struct AgentProcess {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub guard: Arc<dyn ProcessGuard>,
}

pub trait ProcessRuntime: Send + Sync {
    fn spawn(&self, spec: ProcessSpawnSpec) -> ProcessFuture<'_, Result<AgentProcess, ProcessError>>;
}
