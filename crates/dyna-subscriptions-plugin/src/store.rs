use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{
    DigestBuffer, FeedDedupRecord, FeedRateWindow, KeyState, SubIndex, SubscriptionRecord,
};

pub(crate) const NS_SUBS: &str = "dyna_subs_records";
pub(crate) const NS_SUB_INDEX: &str = "dyna_subs_index";
pub(crate) const NS_STATE: &str = "dyna_subs_state";
pub(crate) const NS_DIGEST: &str = "dyna_subs_digest";
pub(crate) const NS_FEED_DEDUP: &str = "dyna_subs_feed_dedup";
pub(crate) const NS_FEED_RATE: &str = "dyna_subs_feed_rate";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 8;

pub(crate) fn sub_key(id: &str) -> String {
    format!("sub:{id}")
}

pub(crate) fn index_key() -> String {
    "index".to_owned()
}

pub(crate) fn state_key(sub_id: &str) -> String {
    format!("state:{sub_id}")
}

pub(crate) fn digest_key(sub_id: &str) -> String {
    format!("digest:{sub_id}")
}

pub(crate) fn dedup_key(room_id: &str, service: &str, msg_id: &str) -> String {
    format!("dedup:{room_id}:{service}:{msg_id}")
}

pub(crate) fn rate_key(room_id: &str, service: &str) -> String {
    format!("rate:{room_id}:{service}")
}

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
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
        Some(v) => Ok(Some(Versioned {
            value: decode(v)?,
            version: res.version,
        })),
        None => Ok(None),
    }
}

pub(crate) async fn get_index<H: Host + ?Sized>(
    host: &H,
) -> Result<Versioned<SubIndex>, HostError> {
    Ok(get_kv(host, NS_SUB_INDEX, &index_key())
        .await?
        .unwrap_or(Versioned {
            value: SubIndex::default(),
            version: 0,
        }))
}

pub(crate) async fn get_sub<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<Option<Versioned<SubscriptionRecord>>, HostError> {
    get_kv(host, NS_SUBS, &sub_key(id)).await
}

pub(crate) async fn get_state<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Versioned<KeyState>, HostError> {
    Ok(get_kv(host, NS_STATE, &state_key(sub_id))
        .await?
        .unwrap_or(Versioned {
            value: KeyState::default(),
            version: 0,
        }))
}

pub(crate) async fn get_digest<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Versioned<DigestBuffer>, HostError> {
    Ok(get_kv(host, NS_DIGEST, &digest_key(sub_id))
        .await?
        .unwrap_or(Versioned {
            value: DigestBuffer::default(),
            version: 0,
        }))
}

pub(crate) async fn get_feed_dedup<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    service: &str,
    msg_id: &str,
) -> Result<Option<Versioned<FeedDedupRecord>>, HostError> {
    get_kv(host, NS_FEED_DEDUP, &dedup_key(room_id, service, msg_id)).await
}

pub(crate) async fn get_feed_rate<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    service: &str,
) -> Result<Versioned<FeedRateWindow>, HostError> {
    Ok(get_kv(host, NS_FEED_RATE, &rate_key(room_id, service))
        .await?
        .unwrap_or(Versioned {
            value: FeedRateWindow::default(),
            version: 0,
        }))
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
) -> Result<KvBatchRes, HostError> {
    let req = KvBatchReq { ops };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    if !res.applied {
        return Err(HostError::new("cas_conflict", "storage version conflict"));
    }
    Ok(res)
}

pub(crate) fn is_cas_conflict(err: &HostError) -> bool {
    err.code == "cas_conflict"
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("{op} exceeded {MAX_CAS_ATTEMPTS} CAS retries"),
    )
}
