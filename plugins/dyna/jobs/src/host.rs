use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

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

#[cfg(target_arch = "wasm32")]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(feature = "native")]
#[derive(Default)]
pub(crate) struct Gate(tokio::sync::Mutex<()>);

#[cfg(feature = "native")]
impl Gate {
    pub(crate) async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.lock().await
    }
}

#[cfg(not(feature = "native"))]
#[derive(Default)]
pub(crate) struct Gate;

#[cfg(not(feature = "native"))]
pub(crate) struct Held;

#[cfg(not(feature = "native"))]
impl Gate {
    pub(crate) async fn hold(&self) -> Held {
        Held
    }
}

pub(crate) trait Host: Sync {
    fn gate(&self) -> &Gate;

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    #[cfg(any(feature = "native", test))]
    fn job_wait(
        &self,
        event: dyna_session_contracts::JobWait,
    ) -> HostFuture<'_, Result<bool, HostError>>;

    fn sleep(&self, ms: u64) -> HostFuture<'_, ()>;

    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
}

pub(crate) async fn call_json<Req, Res>(
    host: &dyn Host,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<Res, HostError>
where
    Req: Serialize,
    Res: DeserializeOwned,
{
    let output = host.call(service, method, encode(request)?).await?;
    decode(output)
}

pub(crate) async fn call_void<Req: Serialize>(
    host: &dyn Host,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<(), HostError> {
    host.call(service, method, encode(request)?).await?;
    Ok(())
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|error| HostError::new("serialize", error.to_string()))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("deserialize", error.to_string()))
}

#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}
