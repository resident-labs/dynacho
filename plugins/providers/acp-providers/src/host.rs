use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::manifest::STORAGE_SERVICE;

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorOrigin {
    Local,
    VendorReply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub code: String,
    pub message: String,
    origin: ErrorOrigin,
}

impl HostError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            origin: ErrorOrigin::Local,
        }
    }

    pub(crate) fn vendor_reply(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            origin: ErrorOrigin::VendorReply,
            ..Self::new(code, message)
        }
    }

    pub(crate) fn is_vendor_reply(&self) -> bool {
        self.origin == ErrorOrigin::VendorReply
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HostError {}

pub trait Host: Send + Sync {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>>;

    fn now_secs(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
}

pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|err| HostError::new("decode", err.to_string()))
}

pub fn encode<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|err| HostError::new("encode", err.to_string()))
}

pub async fn call_json<H: Host + ?Sized, Req: Serialize, Res: DeserializeOwned>(
    host: &H,
    service: &str,
    method: &str,
    req: &Req,
) -> Result<Res, HostError> {
    let payload = encode(req)?;
    let raw = host.call(service, method, payload).await?;
    decode(raw)
}

pub async fn call_void<H: Host + ?Sized, Req: Serialize>(
    host: &H,
    service: &str,
    method: &str,
    req: &Req,
) -> Result<(), HostError> {
    let payload = encode(req)?;
    let _ = host.call(service, method, payload).await?;
    Ok(())
}

pub async fn kv_get<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, STORAGE_SERVICE, "kv_get", &req).await?;
    match res.value {
        Some(value) => decode(value).map(Some),
        None => Ok(None),
    }
}

pub async fn kv_put<H: Host + ?Sized, T: Serialize>(
    host: &H,
    namespace: &str,
    key: &str,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_void(host, STORAGE_SERVICE, "kv_put", &req).await
}

pub async fn kv_delete<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, STORAGE_SERVICE, "kv_delete", &req).await
}

pub async fn kv_list<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<KvEntry>, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, STORAGE_SERVICE, "kv_list", &req).await?;
    Ok(res.entries)
}

pub fn random_hex(bytes_len: usize) -> Result<String, HostError> {
    let mut buf = vec![0u8; bytes_len];
    getrandom::fill(&mut buf).map_err(|err| HostError::new("entropy", err.to_string()))?;
    let mut out = String::with_capacity(bytes_len * 2);
    for byte in buf {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}
