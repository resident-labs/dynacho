use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{GoalJournal, ReplayRecord, RoomGoals};

pub(crate) const NS_ROOM: &str = "dyna_goals_room";
pub(crate) const NS_JOURNAL: &str = "dyna_goals_journal";
pub(crate) const NS_REPLAYS: &str = "dyna_goals_replays";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) fn room_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn journal_key(room_id: &str, goal_id: &str) -> String {
    format!("journal:{room_id}:{goal_id}")
}

pub(crate) fn replay_key(room_id: &str, caller: &str, client_id: &str) -> String {
    format!("replay:{room_id}:{caller}:{client_id}")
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

pub(crate) async fn get_room_goals<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Versioned<RoomGoals>, HostError> {
    Ok(get_kv(host, NS_ROOM, &room_key(room_id))
        .await?
        .unwrap_or(Versioned {
            value: RoomGoals::default(),
            version: 0,
        }))
}

pub(crate) async fn get_journal<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    goal_id: &str,
) -> Result<Versioned<GoalJournal>, HostError> {
    Ok(get_kv(host, NS_JOURNAL, &journal_key(room_id, goal_id))
        .await?
        .unwrap_or(Versioned {
            value: GoalJournal::default(),
            version: 0,
        }))
}

pub(crate) async fn get_replay<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    caller: &str,
    client_id: &str,
) -> Result<Option<Versioned<ReplayRecord>>, HostError> {
    get_kv(host, NS_REPLAYS, &replay_key(room_id, caller, client_id)).await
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
