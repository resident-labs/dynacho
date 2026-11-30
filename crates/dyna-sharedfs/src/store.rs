use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, encode};

const MAX_CAS_ATTEMPTS: usize = 4;

pub(crate) async fn get<H, T>(host: &H, namespace: &str, key: &str) -> Result<Option<T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let (value, _) = get_versioned(host, namespace, key).await?;
    Ok(value)
}

pub(crate) async fn get_versioned<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<(Option<T>, u64), HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let parsed = res
        .value
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .transpose()?;
    Ok((parsed, res.version))
}

pub(crate) async fn put_cas<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
    value: &T,
) -> Result<(), HostError>
where
    H: Host,
    T: Serialize,
{
    let encoded = encode(value)?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (_, version) = get_versioned::<H, serde_json::Value>(host, namespace, key).await?;
        let req = KvBatchReq {
            ops: vec![KvBatchOp::Put {
                namespace: namespace.to_owned(),
                key: key.to_owned(),
                value: encoded.clone(),
                expected_version: Some(version),
            }],
        };
        let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
        if res.applied {
            return Ok(());
        }
    }
    Err(HostError::new(
        "cas_conflict",
        format!("failed to persist {namespace}/{key} after {MAX_CAS_ATTEMPTS} attempts"),
    ))
}

pub(crate) async fn list_prefix<H, T>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    res.entries
        .into_iter()
        .map(|entry| {
            serde_json::from_value(entry.value)
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .collect()
}
