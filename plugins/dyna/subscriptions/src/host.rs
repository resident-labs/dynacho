use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

#[cfg(target_arch = "wasm32")]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostError {
    pub code: String,
    pub message: String,
}

impl HostError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[cfg(feature = "native")]
#[derive(Default)]
pub(crate) struct Gate {
    lock: tokio::sync::Mutex<()>,
    github_due_at: AtomicI64,
}

#[cfg(feature = "native")]
impl Gate {
    pub(crate) async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    pub(crate) fn github_poll_due_at(&self) -> i64 {
        self.github_due_at.load(Ordering::SeqCst)
    }

    pub(crate) fn set_github_poll_due_at(&self, due_at_ms: i64) {
        self.github_due_at.store(due_at_ms, Ordering::SeqCst);
    }

    pub(crate) fn clear_github_due_at(&self) {
        self.github_due_at.store(0, Ordering::SeqCst);
    }
}

#[cfg(not(feature = "native"))]
#[derive(Default)]
pub(crate) struct Gate {
    github_due_at: AtomicI64,
}

#[cfg(not(feature = "native"))]
pub(crate) struct Held;

#[cfg(not(feature = "native"))]
impl Gate {
    pub(crate) async fn hold(&self) -> Held {
        Held
    }

    pub(crate) fn github_poll_due_at(&self) -> i64 {
        self.github_due_at.load(Ordering::SeqCst)
    }

    pub(crate) fn set_github_poll_due_at(&self, due_at_ms: i64) {
        self.github_due_at.store(due_at_ms, Ordering::SeqCst);
    }

    pub(crate) fn clear_github_due_at(&self) {
        self.github_due_at.store(0, Ordering::SeqCst);
    }
}

pub(crate) trait Host: Send + Sync {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>>;

    fn log(&self, _level: &str, _message: &str) {}

    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
}

pub(crate) async fn call_json<H, Req, Res>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<Res, HostError>
where
    H: Host + ?Sized,
    Req: Serialize + ?Sized,
    Res: DeserializeOwned,
{
    let raw = host.call(service, method, encode(request)?).await?;
    decode(raw)
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|err| HostError::new("decode", err.to_string()))
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|err| HostError::new("encode", err.to_string()))
}

#[cfg(any(all(target_arch = "wasm32", target_os = "wasi"), test))]
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}
