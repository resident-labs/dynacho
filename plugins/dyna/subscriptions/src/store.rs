use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::github_observe::{GithubRepoSnapshot, ObservedTransition};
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
pub(crate) const NS_GITHUB_SNAP: &str = "dyna_subs_github_snap";
pub(crate) const NS_GITHUB_TRANSITIONS: &str = "dyna_subs_github_tx";
pub(crate) const NS_GITHUB_DELIVERED: &str = "dyna_subs_github_del";
pub(crate) const NS_DIGEST_EVENTS: &str = "dyna_subs_digest_events";
pub(crate) const NS_DIGEST_CONSUMED: &str = "dyna_subs_digest_consumed";
pub(crate) const SINK_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const CONSUMED_EXTRA_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const RETRY_HORIZON_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const SUB_PREFIX: &str = "sub:";
pub(crate) const STATE_PREFIX: &str = "state:";
pub(crate) const DIGEST_PREFIX: &str = "digest:";
pub(crate) const GITHUB_SNAP_PREFIX: &str = "gh_repo:";
pub(crate) const GITHUB_TX_PREFIX: &str = "tx:";

pub(crate) fn sub_key(id: &str) -> String {
    format!("{SUB_PREFIX}{id}")
}

pub(crate) fn index_key() -> String {
    "index".to_owned()
}

pub(crate) fn state_key(sub_id: &str) -> String {
    format!("{STATE_PREFIX}{sub_id}")
}

pub(crate) fn digest_key(sub_id: &str) -> String {
    format!("{DIGEST_PREFIX}{sub_id}")
}

pub(crate) fn dedup_key(room_id: &str, service: &str, msg_id: &str) -> String {
    format!("dedup:{room_id}:{service}:{msg_id}")
}

pub(crate) fn rate_key(room_id: &str, service: &str) -> String {
    format!("rate:{room_id}:{service}")
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value.map(decode).transpose()
}

async fn put_kv<H: Host + ?Sized, T: Serialize>(
    host: &H,
    namespace: &str,
    key: String,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key,
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

async fn delete_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    key: String,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

async fn list_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<KvListRes, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    call_json(host, services::STORAGE, "kv_list", &req).await
}

pub(crate) async fn get_counter<H: Host + ?Sized>(host: &H) -> Result<SubIndex, HostError> {
    Ok(get_kv(host, NS_SUB_INDEX, &index_key())
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_counter<H: Host + ?Sized>(
    host: &H,
    counter: &SubIndex,
) -> Result<(), HostError> {
    put_kv(host, NS_SUB_INDEX, index_key(), counter).await
}

pub(crate) async fn get_sub<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<Option<SubscriptionRecord>, HostError> {
    get_kv(host, NS_SUBS, &sub_key(id)).await
}

pub(crate) async fn put_sub<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
) -> Result<(), HostError> {
    put_kv(host, NS_SUBS, sub_key(&sub.id), sub).await
}

pub(crate) async fn list_subs<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<SubscriptionRecord>, HostError> {
    let res = list_kv(host, NS_SUBS, SUB_PREFIX).await?;
    let mut subs = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        match decode(entry.value) {
            Ok(sub) => subs.push(sub),
            Err(err) => host.log(
                "warn",
                &format!("skipping undecodable subscription {}: {}", entry.key, err.message),
            ),
        }
    }
    Ok(subs)
}

pub(crate) async fn delete_sub<H: Host + ?Sized>(host: &H, id: &str) -> Result<(), HostError> {
    delete_kv(host, NS_SUBS, sub_key(id)).await?;
    delete_kv(host, NS_STATE, state_key(id)).await?;
    delete_kv(host, NS_DIGEST, digest_key(id)).await
}

pub(crate) async fn list_keys<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<String>, HostError> {
    let res = list_kv(host, namespace, prefix).await?;
    Ok(res.entries.into_iter().map(|e| e.key).collect())
}

pub(crate) async fn delete_key<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    key: String,
) -> Result<(), HostError> {
    delete_kv(host, namespace, key).await
}

pub(crate) async fn get_state<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<KeyState, HostError> {
    Ok(get_kv(host, NS_STATE, &state_key(sub_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_state<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    state: &KeyState,
) -> Result<(), HostError> {
    put_kv(host, NS_STATE, state_key(sub_id), state).await
}

pub(crate) async fn get_digest<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<DigestBuffer, HostError> {
    Ok(get_kv(host, NS_DIGEST, &digest_key(sub_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_digest<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    digest: &DigestBuffer,
) -> Result<(), HostError> {
    put_kv(host, NS_DIGEST, digest_key(sub_id), digest).await
}

pub(crate) async fn get_feed_dedup<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    service: &str,
    msg_id: &str,
) -> Result<Option<FeedDedupRecord>, HostError> {
    get_kv(host, NS_FEED_DEDUP, &dedup_key(room_id, service, msg_id)).await
}

pub(crate) async fn put_feed_dedup<H: Host + ?Sized>(
    host: &H,
    ids: (&str, &str, &str),
    record: &FeedDedupRecord,
) -> Result<(), HostError> {
    let (room_id, service, msg_id) = ids;
    put_kv(host, NS_FEED_DEDUP, dedup_key(room_id, service, msg_id), record).await
}

pub(crate) async fn get_feed_rate<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    service: &str,
) -> Result<FeedRateWindow, HostError> {
    Ok(get_kv(host, NS_FEED_RATE, &rate_key(room_id, service))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_feed_rate<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    service: &str,
    window: &FeedRateWindow,
) -> Result<(), HostError> {
    put_kv(host, NS_FEED_RATE, rate_key(room_id, service), window).await
}

pub(crate) async fn get_kv_raw<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<T>, HostError> {
    get_kv(host, namespace, key).await
}

pub(crate) async fn put_kv_raw<H: Host + ?Sized, T: Serialize>(
    host: &H,
    namespace: &str,
    key: String,
    value: &T,
) -> Result<(), HostError> {
    put_kv(host, namespace, key, value).await
}

pub(crate) fn github_snap_key(canon_repo: &str) -> String {
    format!("{GITHUB_SNAP_PREFIX}{canon_repo}")
}

pub(crate) async fn get_github_snap<H: Host + ?Sized>(
    host: &H,
    canon_repo: &str,
) -> Result<Option<GithubRepoSnapshot>, HostError> {
    get_kv(host, NS_GITHUB_SNAP, &github_snap_key(canon_repo)).await
}

pub(crate) async fn put_github_snap<H: Host + ?Sized>(
    host: &H,
    canon_repo: &str,
    snap: &GithubRepoSnapshot,
) -> Result<(), HostError> {
    put_kv(host, NS_GITHUB_SNAP, github_snap_key(canon_repo), snap).await
}

pub(crate) fn github_tx_key(tx_id: &str) -> String {
    format!("{GITHUB_TX_PREFIX}{tx_id}")
}

pub(crate) fn github_del_key(tx_id: &str, dest_key: &str) -> String {
    format!("del:{tx_id}:{dest_key}")
}

pub(crate) async fn put_github_transition<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
) -> Result<(), HostError> {
    put_kv(host, NS_GITHUB_TRANSITIONS, github_tx_key(&tx.id), tx).await
}

pub(crate) async fn list_github_transitions<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<ObservedTransition>, HostError> {
    let res = list_kv(host, NS_GITHUB_TRANSITIONS, GITHUB_TX_PREFIX).await?;
    let mut out = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        match decode(entry.value) {
            Ok(tx) => out.push(tx),
            Err(err) => host.log(
                "warn",
                &format!("skipping undecodable github transition {}: {}", entry.key, err.message),
            ),
        }
    }
    out.sort_by(|a, b| {
        a.observed_at_ms
            .cmp(&b.observed_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

pub(crate) async fn delete_github_transition<H: Host + ?Sized>(
    host: &H,
    tx_id: &str,
) -> Result<(), HostError> {
    delete_kv(host, NS_GITHUB_TRANSITIONS, github_tx_key(tx_id)).await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ExpiryMarker {
    expires_at_ms: i64,
}

pub(crate) async fn is_github_delivered<H: Host + ?Sized>(
    host: &H,
    tx_id: &str,
    dest_key: &str,
    now_ms: i64,
) -> Result<bool, HostError> {
    let val: Option<Value> = get_kv(host, NS_GITHUB_DELIVERED, &github_del_key(tx_id, dest_key)).await?;
    Ok(match val {
        Some(Value::Bool(b)) => b,
        Some(other) => decode::<ExpiryMarker>(other).is_ok_and(|m| m.expires_at_ms > now_ms),
        None => false,
    })
}

pub(crate) async fn mark_github_delivered<H: Host + ?Sized>(
    host: &H,
    tx_id: &str,
    dest_key: &str,
    expires_at_ms: i64,
) -> Result<(), HostError> {
    let marker = ExpiryMarker { expires_at_ms };
    put_kv(host, NS_GITHUB_DELIVERED, github_del_key(tx_id, dest_key), &marker).await
}

pub(crate) async fn prune_expired_github_producer_rows<H: Host + ?Sized>(
    host: &H,
    now_ms: i64,
) {
    if let Ok(res) = list_kv(host, NS_GITHUB_DELIVERED, "del:").await {
        for entry in res.entries {
            if let Ok(m) = decode::<ExpiryMarker>(entry.value)
                && m.expires_at_ms <= now_ms
            {
                let _ = delete_kv(host, NS_GITHUB_DELIVERED, entry.key).await;
            }
        }
    }
    if let Ok(res) = list_kv(host, NS_DIGEST_EVENTS, "digest/").await {
        for entry in res.entries {
            if let Ok(rec) = decode::<DigestEventRecord>(entry.value)
                && rec.expires_at_ms <= now_ms
            {
                let _ = delete_kv(host, NS_DIGEST_EVENTS, entry.key).await;
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct DigestEventRecord {
    pub entry: crate::models::DigestEntry,
    pub expires_at_ms: i64,
}

pub(crate) fn digest_event_key(sub_id: &str, tx_id: &str) -> String {
    format!("digest/{sub_id}/{tx_id}")
}

pub(crate) fn digest_consumed_key(sub_id: &str, tx_id: &str) -> String {
    format!("consumed/{sub_id}/{tx_id}")
}

pub(crate) async fn put_digest_event<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    record: &DigestEventRecord,
) -> Result<(), HostError> {
    put_kv(host, NS_DIGEST_EVENTS, digest_event_key(sub_id, tx_id), record).await
}

pub(crate) async fn list_digest_events<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Vec<(String, DigestEventRecord)>, HostError> {
    let prefix = format!("digest/{sub_id}/");
    let res = list_kv(host, NS_DIGEST_EVENTS, &prefix).await?;
    let mut out = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let Some(tx_id) = entry.key.strip_prefix(&prefix) else {
            continue;
        };
        if let Ok(rec) = decode::<DigestEventRecord>(entry.value) {
            out.push((tx_id.to_owned(), rec));
        }
    }
    Ok(out)
}

pub(crate) async fn is_digest_consumed<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    now_ms: i64,
) -> Result<bool, HostError> {
    let marker: Option<ExpiryMarker> =
        get_kv(host, NS_DIGEST_CONSUMED, &digest_consumed_key(sub_id, tx_id)).await?;
    Ok(marker.is_some_and(|m| m.expires_at_ms > now_ms))
}

pub(crate) async fn mark_digest_consumed<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    expires_at_ms: i64,
) -> Result<(), HostError> {
    let marker = ExpiryMarker { expires_at_ms };
    put_kv(host, NS_DIGEST_CONSUMED, digest_consumed_key(sub_id, tx_id), &marker).await
}

pub(crate) async fn count_waiting_digest<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) -> Result<usize, HostError> {
    let mut count = get_digest(host, sub_id).await?.entries.len();
    for (tx_id, item) in list_digest_events(host, sub_id).await? {
        if item.expires_at_ms > now_ms && !is_digest_consumed(host, sub_id, &tx_id, now_ms).await? {
            count += 1;
        }
    }
    Ok(count)
}

pub(crate) async fn drain_digest_entries<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) -> Result<(Vec<crate::models::DigestEntry>, bool), HostError> {
    prune_expired_digest_consumed(host, sub_id, now_ms).await;
    let mut entries = get_digest(host, sub_id).await?.entries;
    let had_legacy = !entries.is_empty();
    for (tx_id, item) in list_digest_events(host, sub_id).await? {
        if item.expires_at_ms <= now_ms || is_digest_consumed(host, sub_id, &tx_id, now_ms).await? {
            continue;
        }
        let consumed_expires = item.expires_at_ms.saturating_add(CONSUMED_EXTRA_TTL_MS);
        mark_digest_consumed(host, sub_id, &tx_id, consumed_expires).await?;
        entries.push(item.entry);
    }
    Ok((entries, had_legacy))
}

async fn prune_expired_digest_consumed<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) {
    let prefix = format!("consumed/{sub_id}/");
    let Ok(res) = list_kv(host, NS_DIGEST_CONSUMED, &prefix).await else {
        return;
    };
    for entry in res.entries {
        if let Ok(m) = decode::<ExpiryMarker>(entry.value)
            && m.expires_at_ms <= now_ms
        {
            let _ = delete_kv(host, NS_DIGEST_CONSUMED, entry.key).await;
        }
    }
}
