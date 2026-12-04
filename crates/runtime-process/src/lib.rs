#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub const AGENT_CLI_RUNTIME_SERVICE: &str = "service.agent_cli_runtime";

pub const METHOD_PROCESS_SPAWN: &str = "process_spawn";
pub const METHOD_PROCESS_WRITE: &str = "process_write";
pub const METHOD_PROCESS_READ: &str = "process_read";
pub const METHOD_PROCESS_CLOSE: &str = "process_close";

pub const DEFAULT_READ_MAX_BYTES: usize = 64 * 1024;
pub const MAX_READ_MAX_BYTES: usize = 256 * 1024;
pub const DEFAULT_READ_WAIT_MS: u64 = 30_000;
pub const MAX_READ_WAIT_MS: u64 = 60_000;

fn default_read_max_bytes() -> usize {
    DEFAULT_READ_MAX_BYTES
}

fn default_read_wait_ms() -> u64 {
    DEFAULT_READ_WAIT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    pub rel_path: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpawnReq {
    pub owner: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub clear_env: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub stage_files: Vec<StagedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpawnRes {
    pub process_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessWriteReq {
    pub process_id: String,
    pub owner: String,
    #[serde(default)]
    pub data_base64: String,
    #[serde(default)]
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessReadReq {
    pub process_id: String,
    pub owner: String,
    #[serde(default = "default_read_max_bytes")]
    pub max_bytes: usize,
    #[serde(default = "default_read_wait_ms")]
    pub wait_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessReadRes {
    pub stream: String,
    #[serde(default)]
    pub data_base64: String,
    #[serde(default)]
    pub eof: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCloseReq {
    pub process_id: String,
    pub owner: String,
    #[serde(default)]
    pub force: bool,
}
