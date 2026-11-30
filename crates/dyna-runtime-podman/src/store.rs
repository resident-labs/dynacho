use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes,
    KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, call_void, encode};

pub(crate) async fn get<H, T>(host: &H, namespace: &str, key: &str) -> Result<Option<T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    response
        .value
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn put<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
    value: &T,
) -> Result<(), HostError>
where
    H: Host,
    T: Serialize,
{
    let request = KvPutReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn delete<H: Host>(host: &H, namespace: &str, key: &str) -> Result<(), HostError> {
    let request = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &request).await
}

pub(crate) async fn list<H, T>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<(String, T)>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    let mut items = Vec::new();
    for entry in response.entries {
        let parsed = serde_json::from_value::<T>(entry.value)
            .map_err(|error| HostError::new("decode", error.to_string()))?;
        items.push((entry.key, parsed));
    }
    Ok(items)
}

pub(crate) async fn get_versioned<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<(T, u64)>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    let version = response.version;
    response
        .value
        .map(|value| {
            serde_json::from_value(value)
                .map(|parsed| (parsed, version))
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn put_if_absent<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
    value: &T,
) -> Result<bool, HostError>
where
    H: Host,
    T: Serialize,
{
    let req = KvBatchReq {
        ops: vec![KvBatchOp::Put {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value: encode(value)?,
            expected_version: Some(0),
        }],
    };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}

pub(crate) async fn delete_if_version<H: Host>(
    host: &H,
    namespace: &str,
    key: &str,
    expected_version: u64,
) -> Result<bool, HostError> {
    let req = KvBatchReq {
        ops: vec![KvBatchOp::Delete {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            expected_version: Some(expected_version),
        }],
    };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}
