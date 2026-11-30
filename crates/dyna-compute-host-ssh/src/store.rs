use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes, KvPutReq};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, call_void, encode};

pub(crate) async fn get_versioned<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<(Option<T>, u64), HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    let value = response
        .value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .transpose()?;
    Ok((value, response.version))
}

pub(crate) async fn get<H, T>(host: &H, namespace: &str, key: &str) -> Result<Option<T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    Ok(get_versioned(host, namespace, key).await?.0)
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

pub(crate) fn put_op<T: Serialize>(
    namespace: &str,
    key: &str,
    value: &T,
    expected_version: u64,
) -> Result<KvBatchOp, HostError> {
    Ok(KvBatchOp::Put {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
        expected_version: Some(expected_version),
    })
}

pub(crate) async fn cas_batch<H: Host>(host: &H, ops: Vec<KvBatchOp>) -> Result<bool, HostError> {
    let request = KvBatchReq { ops };
    let response: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &request).await?;
    Ok(response.applied)
}
