use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, encode};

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
