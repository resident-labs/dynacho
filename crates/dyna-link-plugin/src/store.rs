use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{AllowRecord, TokenRecord};

pub(crate) const NS_TOKENS: &str = "dyna_link_tokens";
pub(crate) const NS_SESS: &str = "dyna_link_sess";
pub(crate) const NS_ALLOW: &str = "dyna_link_allow";

pub(crate) fn token_key(hash: &str) -> String {
    format!("tok:{hash}")
}

pub(crate) fn sess_prefix(session_id: &str) -> String {
    format!("sesstok:{session_id}:")
}

pub(crate) fn sess_key(session_id: &str, hash: &str) -> String {
    format!("{}{hash}", sess_prefix(session_id))
}

pub(crate) fn allow_key(service: &str) -> String {
    format!("svc:{service}")
}

pub(crate) fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    hex_encode(&digest)
}

pub(crate) fn generate_token() -> Result<String, HostError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| HostError::new("rng_failed", err.to_string()))?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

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
                .map_err(|err| HostError::new("storage_decode", err.to_string()))
        })
        .transpose()
}

pub(crate) async fn list_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<KvEntry>, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    Ok(res.entries)
}

pub(crate) async fn put_kv<H: Host + ?Sized, T: Serialize>(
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

pub(crate) async fn delete_kv<H: Host + ?Sized>(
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

pub(crate) async fn get_token_by_raw<H: Host + ?Sized>(
    host: &H,
    raw_token: &str,
) -> Result<Option<TokenRecord>, HostError> {
    let hash = sha256_hex(raw_token);
    get_kv(host, NS_TOKENS, &token_key(&hash)).await
}

pub(crate) async fn get_allow<H: Host + ?Sized>(
    host: &H,
    service: &str,
) -> Result<Option<AllowRecord>, HostError> {
    get_kv(host, NS_ALLOW, &allow_key(service)).await
}

pub(crate) async fn list_allow<H: Host + ?Sized>(host: &H) -> Result<Vec<AllowRecord>, HostError> {
    let mut records = Vec::new();
    for entry in list_kv(host, NS_ALLOW, "svc:").await? {
        if let Ok(record) = serde_json::from_value::<AllowRecord>(entry.value) {
            records.push(record);
        }
    }
    records.sort_by(|a, b| a.service.cmp(&b.service));
    Ok(records)
}
