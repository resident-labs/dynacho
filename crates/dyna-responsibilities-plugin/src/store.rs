use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, encode};
use crate::models::SessionHolds;

pub(crate) const NS_SESS: &str = "dyna_resp_sess";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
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

pub(crate) async fn get_session_holds<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Versioned<SessionHolds>, HostError> {
    match get_kv(host, NS_SESS, &sess_key(session_id)).await? {
        Some(found) => Ok(found),
        None => Ok(Versioned {
            value: SessionHolds::default(),
            version: 0,
        }),
    }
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

pub(crate) async fn commit_batch<H: Host + ?Sized>(
    host: &H,
    ops: Vec<KvBatchOp>,
) -> Result<Vec<u64>, HostError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let res: KvBatchRes =
        call_json(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
    if !res.applied {
        return Err(HostError::new("cas_conflict", "storage kv_batch CAS conflict"));
    }
    Ok(res.versions)
}
