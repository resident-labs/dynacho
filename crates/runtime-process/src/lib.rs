#![forbid(unsafe_code)]

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

pub const DEFAULT_READ_MAX_BYTES: usize = 64 * 1024;
pub const MAX_READ_MAX_BYTES: usize = 256 * 1024;
pub const DEFAULT_READ_WAIT_MS: u64 = 30_000;
pub const MAX_READ_WAIT_MS: u64 = 60_000;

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

fn default_read_max_bytes() -> usize {
    DEFAULT_READ_MAX_BYTES
}

fn default_read_wait_ms() -> u64 {
    DEFAULT_READ_WAIT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpawnReq {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub clear_env: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpawnRes {
    pub process_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessWriteReq {
    pub process_id: String,
    #[serde(default)]
    pub data: Vec<u8>,
    #[serde(default)]
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessReadReq {
    pub process_id: String,
    #[serde(default = "default_read_max_bytes")]
    pub max_bytes: usize,
    #[serde(default = "default_read_wait_ms")]
    pub wait_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessReadRes {
    pub stream: String,
    #[serde(default)]
    pub data: Vec<u8>,
    #[serde(default)]
    pub eof: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCloseReq {
    pub process_id: String,
    #[serde(default)]
    pub force: bool,
}

pub trait ProcessRuntime: Send + Sync {
    fn spawn(&self, req: ProcessSpawnReq) -> ProcessFuture<'_, Result<ProcessSpawnRes, ProcessError>>;

    fn write(&self, req: ProcessWriteReq) -> ProcessFuture<'_, Result<(), ProcessError>>;

    fn read(&self, req: ProcessReadReq) -> ProcessFuture<'_, Result<ProcessReadRes, ProcessError>>;

    fn close(&self, req: ProcessCloseReq) -> ProcessFuture<'_, Result<(), ProcessError>>;

    fn close_all(&self) -> ProcessFuture<'_, ()>;
}
