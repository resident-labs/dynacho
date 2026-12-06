use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, encode};

pub(crate) const NS_STATE: &str = "dyna_rooms_ui_state";

pub(crate) async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|error| HostError::new("storage_decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn put_kv<H: Host + ?Sized, T: Serialize + ?Sized>(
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
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

pub(crate) async fn del_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

pub(crate) async fn list_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<(String, T)>, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut entries = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        if let Ok(value) = serde_json::from_value(entry.value) {
            entries.push((entry.key, value));
        }
    }
    Ok(entries)
}
