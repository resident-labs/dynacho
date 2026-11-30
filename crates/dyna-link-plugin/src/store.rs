use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{AllowRecord, SessionTokens, TokenRecord};

pub(crate) const NS_TOKENS: &str = "dyna_link_tokens";
pub(crate) const NS_SESS: &str = "dyna_link_sess";
pub(crate) const NS_ALLOW: &str = "dyna_link_allow";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

pub(crate) fn token_key(hash: &str) -> String {
    format!("tok:{hash}")
}

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) fn allow_key(service: &str) -> String {
    format!("svc:{service}")
}

pub(crate) fn is_cas_conflict(err: &HostError) -> bool {
    err.code == "cas_conflict"
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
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
) -> Result<Option<Versioned<T>>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => {
            let parsed = serde_json::from_value(value)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))?;
            Ok(Some(Versioned {
                value: parsed,
                version: res.version,
            }))
        }
        None => Ok(None),
    }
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

pub(crate) fn put_op<T: Serialize>(
    namespace: &str,
    key: String,
    value: &T,
    expected_version: Option<u64>,
) -> Result<KvBatchOp, HostError> {
    Ok(KvBatchOp::Put {
        namespace: namespace.to_owned(),
        key,
        value: encode(value)?,
        expected_version,
    })
}

pub(crate) fn delete_op(
    namespace: &str,
    key: String,
    expected_version: Option<u64>,
) -> KvBatchOp {
    KvBatchOp::Delete {
        namespace: namespace.to_owned(),
        key,
        expected_version,
    }
}

pub(crate) async fn commit_batch<H: Host + ?Sized>(
    host: &H,
    ops: Vec<KvBatchOp>,
) -> Result<Vec<u64>, HostError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
    if !res.applied {
        return Err(HostError::new("cas_conflict", "storage kv_batch CAS conflict"));
    }
    Ok(res.versions)
}

pub(crate) async fn get_token_by_raw<H: Host + ?Sized>(
    host: &H,
    raw_token: &str,
) -> Result<Option<Versioned<TokenRecord>>, HostError> {
    let hash = sha256_hex(raw_token);
    get_kv(host, NS_TOKENS, &token_key(&hash)).await
}

pub(crate) async fn get_session_tokens<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Versioned<SessionTokens>, HostError> {
    match get_kv(host, NS_SESS, &sess_key(session_id)).await? {
        Some(found) => Ok(found),
        None => Ok(Versioned {
            value: SessionTokens::default(),
            version: 0,
        }),
    }
}

pub(crate) async fn get_allow<H: Host + ?Sized>(
    host: &H,
    service: &str,
) -> Result<Option<Versioned<AllowRecord>>, HostError> {
    get_kv(host, NS_ALLOW, &allow_key(service)).await
}
