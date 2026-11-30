use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{
    OpBucket, OpIndexEntry, OpRoomsIndex, QuestionIndexEntry, ReplayRecord, RoomGrants,
    RoomQuestions,
};

pub(crate) const NS_ROOM_OPS: &str = "dyna_ops_room";
pub(crate) const NS_GLOBAL_OPS: &str = "dyna_ops_global";
pub(crate) const NS_OP_INDEX: &str = "dyna_ops_index";
pub(crate) const NS_ROOM_QUESTIONS: &str = "dyna_ops_questions";
pub(crate) const NS_QUESTION_INDEX: &str = "dyna_ops_question_index";
pub(crate) const NS_GRANTS: &str = "dyna_ops_grants";
pub(crate) const NS_REPLAYS: &str = "dyna_ops_replays";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 8;

pub(crate) fn bucket_location(room_id: &str) -> (&'static str, String) {
    if room_id.is_empty() {
        (NS_GLOBAL_OPS, "global".to_owned())
    } else {
        (NS_ROOM_OPS, format!("room:{room_id}"))
    }
}

pub(crate) fn op_index_key(op_id: &str) -> String {
    format!("op:{op_id}")
}

pub(crate) fn op_rooms_key() -> String {
    "rooms".to_owned()
}

pub(crate) fn room_questions_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn question_index_key(question_id: &str) -> String {
    format!("question:{question_id}")
}

pub(crate) fn grants_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn replay_key(
    method: &str,
    caller_kind: &str,
    caller_id: &str,
    client_id: &str,
) -> String {
    format!("replay:{method}:{caller_kind}:{caller_id}:{client_id}")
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

pub(crate) async fn get_op_bucket<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Versioned<OpBucket>, HostError> {
    let (ns, key) = bucket_location(room_id);
    Ok(get_kv(host, ns, &key).await?.unwrap_or(Versioned {
        value: OpBucket::default(),
        version: 0,
    }))
}

pub(crate) async fn get_op_index<H: Host + ?Sized>(
    host: &H,
    op_id: &str,
) -> Result<Option<OpIndexEntry>, HostError> {
    Ok(get_kv(host, NS_OP_INDEX, &op_index_key(op_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn get_op_rooms<H: Host + ?Sized>(
    host: &H,
) -> Result<Versioned<OpRoomsIndex>, HostError> {
    Ok(get_kv(host, NS_OP_INDEX, &op_rooms_key())
        .await?
        .unwrap_or(Versioned {
            value: OpRoomsIndex::default(),
            version: 0,
        }))
}

pub(crate) async fn get_room_questions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Versioned<RoomQuestions>, HostError> {
    Ok(get_kv(host, NS_ROOM_QUESTIONS, &room_questions_key(room_id))
        .await?
        .unwrap_or(Versioned {
            value: RoomQuestions::default(),
            version: 0,
        }))
}

pub(crate) async fn get_question_index<H: Host + ?Sized>(
    host: &H,
    question_id: &str,
) -> Result<Option<QuestionIndexEntry>, HostError> {
    Ok(get_kv(host, NS_QUESTION_INDEX, &question_index_key(question_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn get_grants<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Versioned<RoomGrants>, HostError> {
    Ok(get_kv(host, NS_GRANTS, &grants_key(room_id))
        .await?
        .unwrap_or(Versioned {
            value: RoomGrants::default(),
            version: 0,
        }))
}

pub(crate) async fn get_replay<H: Host + ?Sized>(
    host: &H,
    key: &str,
) -> Result<Option<ReplayRecord>, HostError> {
    Ok(get_kv(host, NS_REPLAYS, key).await?.map(|v| v.value))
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
