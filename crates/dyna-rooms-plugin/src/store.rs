use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes, LogAppendReq, LogAppendRes, LogReadReq,
    LogReadRes,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{BridgeTokenRecord, FeedEntry, RoomMeta, RoomTree, SessionRuntime};

pub(crate) const NS_META: &str = "dyna_rooms_meta";
pub(crate) const NS_TREE: &str = "dyna_rooms_tree";
pub(crate) const NS_SESS: &str = "dyna_rooms_sess";
pub(crate) const NS_TOKENS: &str = "dyna_rooms_tokens";
pub(crate) const NS_INDEX: &str = "dyna_rooms_index";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) fn is_cas_conflict(err: &HostError) -> bool {
    err.code == "cas_conflict"
}

fn is_seq_conflict(err: &HostError) -> bool {
    matches!(err.code.as_str(), "conflict" | "seq_conflict")
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
}

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

pub(crate) fn room_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) fn token_key(hash: &str) -> String {
    format!("tok:{hash}")
}

pub(crate) fn sess_room_key(session_id: &str) -> String {
    format!("sess_room:{session_id}")
}

pub(crate) fn feed_stream(room_id: &str) -> String {
    format!("dyna.room.{room_id}.feed")
}

pub(crate) fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    hex_encode(&digest)
}

pub(crate) fn generate_token() -> Result<String, HostError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| HostError::new("rng_failed", error.to_string()))?;
    Ok(hex_encode(&bytes))
}

pub(crate) fn generate_id(prefix: &str) -> Result<String, HostError> {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes)
        .map_err(|error| HostError::new("rng_failed", error.to_string()))?;
    Ok(format!("{prefix}_{}", hex_encode(&bytes)))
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
                .map_err(|error| HostError::new("storage_decode", error.to_string()))?;
            Ok(Some(Versioned {
                value: parsed,
                version: res.version,
            }))
        }
        None => Ok(None),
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
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
    if !res.applied {
        return Err(HostError::new("cas_conflict", "storage kv_batch CAS conflict"));
    }
    Ok(res.versions)
}

pub(crate) async fn get_meta<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<Versioned<RoomMeta>>, HostError> {
    get_kv(host, NS_META, &room_key(room_id)).await
}

pub(crate) async fn get_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<Versioned<RoomTree>>, HostError> {
    get_kv(host, NS_TREE, &room_key(room_id)).await
}

pub(crate) async fn get_sess<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Versioned<SessionRuntime>, HostError> {
    match get_kv(host, NS_SESS, &sess_key(session_id)).await? {
        Some(found) => Ok(found),
        None => Ok(Versioned {
            value: SessionRuntime::default(),
            version: 0,
        }),
    }
}

pub(crate) async fn get_token<H: Host + ?Sized>(
    host: &H,
    raw_token: &str,
) -> Result<Option<Versioned<BridgeTokenRecord>>, HostError> {
    let hash = sha256_hex(raw_token);
    get_kv(host, NS_TOKENS, &token_key(&hash)).await
}

pub(crate) async fn get_session_room<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    Ok(get_kv::<H, String>(host, NS_INDEX, &sess_room_key(session_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn get_room_ids<H: Host + ?Sized>(
    host: &H,
) -> Result<Versioned<Vec<String>>, HostError> {
    match get_kv(host, NS_INDEX, "rooms").await? {
        Some(found) => Ok(found),
        None => Ok(Versioned {
            value: Vec::new(),
            version: 0,
        }),
    }
}

pub(crate) async fn append_feed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    entry: &FeedEntry,
    expected_seq: u64,
) -> Result<u64, HostError> {
    let req = LogAppendReq {
        stream: feed_stream(room_id),
        data: encode(entry)?,
        expected_seq: Some(expected_seq),
    };
    let res: LogAppendRes = call_json(host, services::STORAGE, "log_append", &req).await?;
    Ok(res.seq)
}

pub(crate) async fn append_feed_reconciling<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    meta_v: &mut Versioned<RoomMeta>,
    entry: &FeedEntry,
) -> Result<u64, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        match append_feed(host, room_id, entry, meta_v.value.feed_seq).await {
            Ok(seq) => {
                meta_v.value.feed_seq = seq;
                return Ok(seq);
            }
            Err(err) if is_seq_conflict(&err) => {
                let tail = read_feed(host, room_id, meta_v.value.feed_seq, None).await?;
                if let Some(last) = tail.last() {
                    meta_v.value.feed_seq = last.seq;
                }
                if let Some(existing) = tail.iter().find(|e| e.id == entry.id) {
                    return Ok(existing.seq);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("append_feed"))
}

pub(crate) async fn read_feed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    after_seq: u64,
    limit: Option<usize>,
) -> Result<Vec<FeedEntry>, HostError> {
    let req = LogReadReq {
        stream: feed_stream(room_id),
        after_seq,
        limit,
    };
    let res: LogReadRes = call_json(host, services::STORAGE, "log_read", &req).await?;
    let mut entries = Vec::with_capacity(res.entries.len());
    for log in res.entries {
        let mut entry: FeedEntry = serde_json::from_value(log.data)
            .map_err(|error| HostError::new("feed_decode", error.to_string()))?;
        entry.seq = log.seq;
        entries.push(entry);
    }
    Ok(entries)
}
