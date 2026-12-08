use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::boxed_tools::{BoxedRuns, BoxedStreamTransport, SubcallSink};
use crate::sandbox::PendingEnsures;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostError {
    pub code: String,
    pub message: String,
}

impl HostError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Default)]
pub(crate) struct Gate(tokio::sync::Mutex<()>);

impl Gate {
    pub(crate) async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.lock().await
    }
}

pub(crate) trait Host: Send + Sync {
    fn clone_host(&self) -> Arc<dyn Host>;

    fn gate(&self) -> &Gate;

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    fn emit<'a>(&'a self, topic: &'a str, payload: Value) -> HostFuture<'a, Result<Value, HostError>>;

    fn job_wait(
        &self,
        event: dyna_session_contracts::JobWait,
    ) -> HostFuture<'_, Result<bool, HostError>>;

    fn boxed_transport(&self) -> Option<Arc<dyn BoxedStreamTransport>> {
        None
    }

    fn boxed_runs(&self) -> &BoxedRuns;

    fn pending_ensures(&self) -> &PendingEnsures;

    fn subcall_sink(&self) -> &SubcallSink;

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
