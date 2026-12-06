use std::collections::VecDeque;

use dyna_room::api::{MAX_FEED_TAIL_LIMIT, ReadFeedTailRes};
use dyna_room::types::Principal;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes, LogReadReq,
    LogReadRes,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{FeedEntry, RoomMeta, RoomTree};
use crate::session_meta::{self, StoredRoomTree};

pub(crate) const NS_META: &str = "dyna_rooms_meta";
pub(crate) const NS_TREE: &str = "dyna_rooms_tree";
pub(crate) const NS_SESS: &str = "dyna_rooms_sess";
pub(crate) const NS_INDEX: &str = "dyna_rooms_index";
pub(crate) const NS_CLIENT_POST: &str = "dyna_rooms_client_post";
pub(crate) const NS_INBOX_EVENTS: &str = "dyna_rooms_inbox_events";
pub(crate) const NS_INBOX_CONSUMED: &str = "dyna_rooms_inbox_consumed";
pub(crate) const SINK_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const CONSUMED_EXTRA_TTL_MS: i64 = 24 * 60 * 60 * 1000;

pub(crate) fn client_post_key(room_id: &str, from: &Principal, client_id: &str) -> String {
    let from_key = match from {
        Principal::Owner => "owner".to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Session { session } => format!("session:{session}"),
        Principal::Service { name } => format!("service:{name}"),
    };
    format!("{room_id}:{from_key}:{client_id}")
}
pub(crate) fn room_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) fn sess_room_key(session_id: &str) -> String {
    format!("sess_room:{session_id}")
}

pub(crate) fn feed_head_key(room_id: &str) -> String {
    format!("feed_head:{room_id}")
}

pub(crate) fn feed_stream(room_id: &str) -> String {
    format!("dyna.room.{room_id}.feed")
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

pub(crate) async fn put_kv<H: Host + ?Sized, T: serde::Serialize>(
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

pub(crate) async fn get_meta<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<RoomMeta>, HostError> {
    get_kv(host, NS_META, &room_key(room_id)).await
}

pub(crate) async fn get_stored_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<StoredRoomTree>, HostError> {
    get_kv(host, NS_TREE, &room_key(room_id)).await
}

pub(crate) async fn get_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<RoomTree>, HostError> {
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    get_tree_for_room(host, &meta).await
}

pub(crate) async fn get_tree_for_room<H: Host + ?Sized>(
    host: &H,
    room: &RoomMeta,
) -> Result<Option<RoomTree>, HostError> {
    let Some(stored) = get_stored_tree(host, &room.id).await? else {
        return Ok(None);
    };
    let parents = session_meta::list_parents(host).await?;
    Ok(Some(stored.into_room_tree(&parents, &room.root_session_id)?))
}

pub(crate) async fn get_tree_for_wake_reconciliation<H: Host + ?Sized>(
    host: &H,
    room: &RoomMeta,
) -> Result<Option<RoomTree>, HostError> {
    match get_tree_for_room(host, room).await {
        Err(err)
            if matches!(
                err.code.as_str(),
                session_meta::MISSING_METADATA | session_meta::MISSING_PARENT
            ) =>
        {
            Ok(None)
        }
        result => result,
    }
}

pub(crate) async fn put_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    tree: &RoomTree,
) -> Result<(), HostError> {
    let stored = StoredRoomTree::from(tree);
    put_kv(host, NS_TREE, &room_key(room_id), &stored).await
}

pub(crate) async fn get_session_room<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    get_kv(host, NS_INDEX, &sess_room_key(session_id)).await
}

pub(crate) async fn get_room_ids<H: Host + ?Sized>(host: &H) -> Result<Vec<String>, HostError> {
    let req = KvListReq {
        namespace: NS_INDEX.to_owned(),
        prefix: "room:".to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    res.entries.into_iter().map(|entry| decode(entry.value)).collect()
}

pub(crate) async fn append_post<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    entry: &FeedEntry,
) -> Result<u64, HostError> {
    let req = LogAppendReq {
        stream: feed_stream(room_id),
        data: encode(entry)?,
    };
    let res: LogAppendRes = call_json(host, services::STORAGE, "log_append", &req).await?;
    let _ = put_kv(host, NS_INDEX, &feed_head_key(room_id), &res.seq).await;
    Ok(res.seq)
}

pub(crate) async fn feed_head<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<u64>, HostError> {
    get_kv(host, NS_INDEX, &feed_head_key(room_id)).await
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

const FEED_TAIL_PAGE: usize = 256;

#[derive(Clone, Copy)]
struct TailSpec {
    limit: usize,
    feed_only: bool,
}

struct TailScan {
    last_raw_seq: Option<u64>,
    entries: VecDeque<FeedEntry>,
}

pub(crate) async fn read_feed_tail<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    limit: usize,
    feed_only: bool,
) -> Result<ReadFeedTailRes, HostError> {
    if limit > MAX_FEED_TAIL_LIMIT {
        return Err(HostError::new(
            "invalid_args",
            format!("read_feed_tail limit cannot exceed {MAX_FEED_TAIL_LIMIT}"),
        ));
    }
    let hint = feed_head(host, room_id).await?.unwrap_or_default();
    let lookback = u64::try_from(limit).unwrap_or(u64::MAX).max(1);
    let start = hint.saturating_sub(lookback);
    let mut scan = scan_tail(host, room_id, (start, None), TailSpec { limit, feed_only }).await?;
    let mut upper = start;
    let mut step = FEED_TAIL_PAGE as u64;
    while upper > 0 && (scan.last_raw_seq.is_none() || scan.entries.len() < limit) {
        let lower = upper.saturating_sub(step);
        let spec = TailSpec {
            limit: limit.saturating_sub(scan.entries.len()),
            feed_only,
        };
        let chunk = scan_tail(host, room_id, (lower, Some(upper)), spec).await?;
        scan.last_raw_seq = scan.last_raw_seq.or(chunk.last_raw_seq);
        step = if chunk.last_raw_seq.is_none() {
            step.saturating_mul(2)
        } else {
            FEED_TAIL_PAGE as u64
        };
        for entry in chunk.entries.into_iter().rev() {
            scan.entries.push_front(entry);
        }
        upper = lower;
    }
    Ok(ReadFeedTailRes {
        head_seq: scan.last_raw_seq.unwrap_or(0),
        entries: scan.entries.into_iter().collect(),
    })
}

async fn scan_tail<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    bounds: (u64, Option<u64>),
    spec: TailSpec,
) -> Result<TailScan, HostError> {
    let (mut after, upper) = bounds;
    let mut last_raw_seq = None;
    let mut entries = VecDeque::with_capacity(spec.limit.min(FEED_TAIL_PAGE));
    loop {
        let page = read_feed(host, room_id, after, Some(FEED_TAIL_PAGE)).await?;
        let Some(last) = page.last() else {
            break;
        };
        if last.seq <= after {
            return Err(HostError::new(
                "feed_cursor",
                "Room feed cursor did not advance",
            ));
        }
        let page_last_seq = last.seq;
        let bounded: Vec<FeedEntry> = match upper {
            Some(max_seq) => page
                .into_iter()
                .take_while(|entry| entry.seq <= max_seq)
                .collect(),
            None => page,
        };
        last_raw_seq = bounded.last().map(|entry| entry.seq).or(last_raw_seq);
        push_tail(&mut entries, bounded, spec);
        if upper.is_some_and(|max_seq| page_last_seq >= max_seq) {
            break;
        }
        after = page_last_seq;
    }
    Ok(TailScan {
        last_raw_seq,
        entries,
    })
}

fn push_tail(kept: &mut VecDeque<FeedEntry>, page: Vec<FeedEntry>, spec: TailSpec) {
    if spec.limit == 0 {
        return;
    }
    for entry in page {
        if spec.feed_only && !entry.is_room_feed() {
            continue;
        }
        if kept.len() == spec.limit {
            kept.pop_front();
        }
        kept.push_back(entry);
    }
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct InboxEventRecord {
    pub room_id: String,
    #[serde(default)]
    pub target_session_id: Option<String>,
    pub text: String,
    pub wake: bool,
    pub immediate: bool,
    #[serde(default)]
    pub attachments: Vec<dyna_room::types::AttachmentRef>,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ConsumedMarker {
    expires_at_ms: i64,
}

pub(crate) fn inbox_event_key(scope: &str, tx_id: &str) -> String {
    format!("inbox/{scope}/{tx_id}")
}

pub(crate) fn inbox_consumed_key(scope: &str, tx_id: &str) -> String {
    format!("consumed/{scope}/{tx_id}")
}

pub(crate) async fn get_inbox_event<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    tx_id: &str,
) -> Result<Option<InboxEventRecord>, HostError> {
    get_kv(host, NS_INBOX_EVENTS, &inbox_event_key(scope, tx_id)).await
}

pub(crate) async fn put_inbox_event<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    tx_id: &str,
    record: &InboxEventRecord,
) -> Result<(), HostError> {
    let mut to_store = record.clone();
    if let Some(existing) = get_inbox_event(host, scope, tx_id).await?
        && existing.expires_at_ms > 0
    {
        to_store.expires_at_ms = existing.expires_at_ms;
    }
    put_kv(host, NS_INBOX_EVENTS, &inbox_event_key(scope, tx_id), &to_store).await
}

pub(crate) async fn is_inbox_consumed<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    tx_id: &str,
    now_ms: i64,
) -> Result<bool, HostError> {
    let marker: Option<ConsumedMarker> =
        get_kv(host, NS_INBOX_CONSUMED, &inbox_consumed_key(scope, tx_id)).await?;
    Ok(marker.is_some_and(|m| m.expires_at_ms > now_ms))
}

pub(crate) async fn mark_inbox_consumed<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    tx_id: &str,
    expires_at_ms: i64,
) -> Result<(), HostError> {
    let marker = ConsumedMarker { expires_at_ms };
    put_kv(host, NS_INBOX_CONSUMED, &inbox_consumed_key(scope, tx_id), &marker).await
}

pub(crate) async fn prune_expired_inbox_events<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    now_ms: i64,
) {
    let req = KvListReq {
        namespace: NS_INBOX_EVENTS.to_owned(),
        prefix: format!("inbox/{scope}/"),
    };
    let Ok(res) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &req).await else {
        return;
    };
    for entry in res.entries {
        if let Ok(rec) = decode::<InboxEventRecord>(entry.value)
            && rec.expires_at_ms <= now_ms
        {
            let _ = del_kv(host, NS_INBOX_EVENTS, &entry.key).await;
        }
    }
}

pub(crate) async fn prune_expired_inbox_consumed<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    now_ms: i64,
) {
    let req = KvListReq {
        namespace: NS_INBOX_CONSUMED.to_owned(),
        prefix: format!("consumed/{scope}/"),
    };
    let Ok(res) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &req).await else {
        return;
    };
    for entry in res.entries {
        if let Ok(m) = decode::<ConsumedMarker>(entry.value)
            && m.expires_at_ms <= now_ms
        {
            let _ = del_kv(host, NS_INBOX_CONSUMED, &entry.key).await;
        }
    }
}
