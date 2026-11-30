use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::models::{ScriptEnd, ServiceMode};

#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptCall {
    pub op: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub lane: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub event: i64,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub opts: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    cancelled: Arc<AtomicBool>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRequest {
    pub script: String,
    pub args: String,
    pub parent: String,
    pub depth: u32,
    pub service_mode: Option<ServiceMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RuntimeError {
    #[error("script execution cancelled")]
    Cancelled,
    #[error("script exceeded memory limit")]
    MemoryLimit,
    #[error("{0}")]
    Execution(String),
}

#[cfg(target_arch = "wasm32")]
pub trait HostBridge {
    fn call(&self, call: ScriptCall) -> BoxFuture<'_, ScriptReply>;
    fn send(&self, call: ScriptCall) -> BoxFuture<'_, ()>;
}

#[cfg(not(target_arch = "wasm32"))]
pub trait HostBridge: Send + Sync {
    fn call(&self, call: ScriptCall) -> BoxFuture<'_, ScriptReply>;
    fn send(&self, call: ScriptCall) -> BoxFuture<'_, ()>;
}

#[cfg(target_arch = "wasm32")]
pub trait ScriptRuntime {
    fn execute<'a>(
        &'a self,
        request: ScriptRequest,
        bridge: Arc<dyn HostBridge>,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<ScriptEnd, RuntimeError>>;
}

#[cfg(not(target_arch = "wasm32"))]
pub trait ScriptRuntime: Send + Sync {
    fn execute<'a>(
        &'a self,
        request: ScriptRequest,
        bridge: Arc<dyn HostBridge>,
        cancel: CancelFlag,
    ) -> BoxFuture<'a, Result<ScriptEnd, RuntimeError>>;
}
