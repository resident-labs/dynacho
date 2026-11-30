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

pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Default)]
pub(crate) struct Gate(tokio::sync::Mutex<()>);

impl Gate {
    pub(crate) async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.lock().await
    }
}

pub(crate) trait Host: Send + Sync {
    fn gate(&self) -> &Gate;

    fn log(&self, _level: &str, _message: &str) {}

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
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
    Req: Serialize,
    Res: DeserializeOwned,
{
    let input = encode(request)?;
    let output = host.call(service, method, input).await?;
    decode(output)
}

pub(crate) async fn call_void<H, Req>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<(), HostError>
where
    H: Host + ?Sized,
    Req: Serialize,
{
    let input = encode(request)?;
    let _ = host.call(service, method, input).await?;
    Ok(())
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|err| HostError::new("serialize", err.to_string()))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|err| HostError::new("deserialize", err.to_string()))
}
