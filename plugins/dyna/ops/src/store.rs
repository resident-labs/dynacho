use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{
    AuthorityRecord, OpBucket, OpIndexEntry, Operation, QuestionIndexEntry, RoomQuestions,
};

pub(crate) const NS_ROOM_OPS: &str = "dyna_ops_room";
pub(crate) const NS_GLOBAL_OPS: &str = "dyna_ops_global";
pub(crate) const NS_OP_INDEX: &str = "dyna_ops_index";
pub(crate) const NS_ROOM_QUESTIONS: &str = "dyna_ops_questions";
pub(crate) const NS_QUESTION_INDEX: &str = "dyna_ops_question_index";
pub(crate) const NS_AUTHORITY: &str = "dyna_ops_authority";
pub(crate) const NS_UI_SELECTION: &str = "dyna_ops_ui_selection";
pub(crate) const NS_GITHUB_OP_PAYLOADS: &str = "dyna_ops_github_payloads";
const ACTIVE_ROOM_KEY: &str = "active_room_id";
const ROOM_PREFIX: &str = "room:";

pub(crate) fn bucket_location(room_id: &str) -> (&'static str, String) {
    if room_id.is_empty() {
        (NS_GLOBAL_OPS, "global".to_owned())
    } else {
        (NS_ROOM_OPS, format!("{ROOM_PREFIX}{room_id}"))
    }
}

pub(crate) fn op_index_key(op_id: &str) -> String {
    format!("op:{op_id}")
}

pub(crate) fn room_questions_key(room_id: &str) -> String {
    format!("{ROOM_PREFIX}{room_id}")
}

pub(crate) fn question_index_key(question_id: &str) -> String {
    format!("question:{question_id}")
}

pub(crate) fn replay_key(
    method: &str,
    scope_kind: &str,
    scope_id: &str,
    client_id: &str,
) -> String {
    format!("replay:{method}:{scope_kind}:{scope_id}:{client_id}")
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

async fn list_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
) -> Result<Vec<(String, T)>, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: ROOM_PREFIX.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut rooms = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let Some(room_id) = entry.key.strip_prefix(ROOM_PREFIX) else {
            continue;
        };
        match decode(entry.value) {
            Ok(value) => rooms.push((room_id.to_owned(), value)),
            Err(err) => host.log(
                "warn",
                &format!("skipping undecodable record {namespace}/{}: {}", entry.key, err.message),
            ),
        }
    }
    Ok(rooms)
}

pub(crate) async fn get_op_bucket<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<OpBucket, HostError> {
    let (ns, key) = bucket_location(room_id);
    Ok(get_kv(host, ns, &key).await?.unwrap_or_default())
}

pub(crate) async fn put_op_bucket<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    bucket: &OpBucket,
) -> Result<(), HostError> {
    let (ns, key) = bucket_location(room_id);
    put_kv(host, ns, key, bucket).await
}

pub(crate) async fn list_op_buckets<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<(String, OpBucket)>, HostError> {
    let mut buckets: Vec<(String, OpBucket)> = list_kv(host, NS_ROOM_OPS).await?;
    buckets.push((String::new(), get_op_bucket(host, "").await?));
    Ok(buckets)
}

pub(crate) async fn get_op_index<H: Host + ?Sized>(
    host: &H,
    op_id: &str,
) -> Result<Option<OpIndexEntry>, HostError> {
    get_kv(host, NS_OP_INDEX, &op_index_key(op_id)).await
}

pub(crate) async fn get_operation<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<(OpIndexEntry, Operation), HostError> {
    let missing = || HostError::new("not_found", format!("operation '{id}' not found"));
    let idx = get_op_index(host, id).await?.ok_or_else(missing)?;
    let op = get_op_bucket(host, &idx.room_id)
        .await?
        .ops
        .into_iter()
        .find(|op| op.id == id)
        .ok_or_else(missing)?;
    Ok((idx, op))
}

pub(crate) async fn put_op_index<H: Host + ?Sized>(
    host: &H,
    op_id: &str,
    room_id: &str,
) -> Result<(), HostError> {
    let entry = OpIndexEntry {
        room_id: room_id.to_owned(),
    };
    put_kv(host, NS_OP_INDEX, op_index_key(op_id), &entry).await
}

pub(crate) async fn get_room_questions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomQuestions, HostError> {
    Ok(get_kv(host, NS_ROOM_QUESTIONS, &room_questions_key(room_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_room_questions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    questions: &RoomQuestions,
) -> Result<(), HostError> {
    put_kv(
        host,
        NS_ROOM_QUESTIONS,
        room_questions_key(room_id),
        questions,
    )
    .await
}

pub(crate) async fn list_room_questions<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<(String, RoomQuestions)>, HostError> {
    list_kv(host, NS_ROOM_QUESTIONS).await
}

pub(crate) async fn get_question_index<H: Host + ?Sized>(
    host: &H,
    question_id: &str,
) -> Result<Option<QuestionIndexEntry>, HostError> {
    get_kv(host, NS_QUESTION_INDEX, &question_index_key(question_id)).await
}

pub(crate) async fn put_question_index<H: Host + ?Sized>(
    host: &H,
    question_id: &str,
    room_id: &str,
) -> Result<(), HostError> {
    let entry = QuestionIndexEntry {
        room_id: room_id.to_owned(),
    };
    put_kv(host, NS_QUESTION_INDEX, question_index_key(question_id), &entry).await
}

fn authority_prefix(room_id: &str) -> String {
    format!("authority/{room_id}/")
}

pub(crate) async fn get_authority<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<AuthorityRecord, HostError> {
    let key = format!("{}{session_id}", authority_prefix(room_id));
    Ok(get_kv(host, NS_AUTHORITY, &key).await?.unwrap_or_default())
}

pub(crate) async fn put_authority<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    record: &AuthorityRecord,
) -> Result<(), HostError> {
    let key = format!("{}{session_id}", authority_prefix(room_id));
    put_kv(host, NS_AUTHORITY, key, record).await
}

pub(crate) async fn list_authority<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<(String, AuthorityRecord)>, HostError> {
    let prefix = authority_prefix(room_id);
    let req = KvListReq {
        namespace: NS_AUTHORITY.to_owned(),
        prefix: prefix.clone(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut records = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let Some(session_id) = entry.key.strip_prefix(&prefix) else {
            continue;
        };
        match decode(entry.value) {
            Ok(record) => records.push((session_id.to_owned(), record)),
            Err(err) => host.log(
                "warn",
                &format!(
                    "skipping undecodable authority record {}: {}",
                    entry.key, err.message
                ),
            ),
        }
    }
    Ok(records)
}

pub(crate) const GITHUB_OP_PAYLOAD_PREFIX: &str = "gh_op:";

pub(crate) fn github_op_payload_key(payload_id: &str) -> String {
    format!("{GITHUB_OP_PAYLOAD_PREFIX}{payload_id}")
}

pub(crate) async fn get_github_op_payload<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    payload_id: &str,
) -> Result<Option<T>, HostError> {
    get_kv(
        host,
        NS_GITHUB_OP_PAYLOADS,
        &github_op_payload_key(payload_id),
    )
    .await
}

pub(crate) async fn put_github_op_payload<H: Host + ?Sized, T: Serialize>(
    host: &H,
    payload_id: &str,
    payload: &T,
) -> Result<(), HostError> {
    put_kv(
        host,
        NS_GITHUB_OP_PAYLOADS,
        github_op_payload_key(payload_id),
        payload,
    )
    .await
}

pub(crate) async fn delete_github_op_payload<H: Host + ?Sized>(
    host: &H,
    payload_id: &str,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NS_GITHUB_OP_PAYLOADS.to_owned(),
        key: github_op_payload_key(payload_id),
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

pub(crate) async fn cleanup_github_op_payload<H: Host + ?Sized>(host: &H, op: &Operation) {
    let Some(payload_id) = op.args.get("payload_id").and_then(Value::as_str) else {
        return;
    };
    if let Err(err) = delete_github_op_payload(host, payload_id).await {
        host.log(
            "warn",
            &format!(
                "failed to delete github payload '{payload_id}' for op '{}': {}",
                op.id, err.message
            ),
        );
    }
}

pub(crate) async fn reclaim_expired_github_payloads<H: Host + ?Sized>(
    host: &H,
    now_ms: i64,
) -> Result<usize, HostError> {
    let req = KvListReq {
        namespace: NS_GITHUB_OP_PAYLOADS.to_owned(),
        prefix: GITHUB_OP_PAYLOAD_PREFIX.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut reclaimed = 0;
    for entry in res.entries {
        let Some(payload_id) = entry.key.strip_prefix(GITHUB_OP_PAYLOAD_PREFIX) else {
            continue;
        };
        let expired = entry
            .value
            .get("expires_at_ms")
            .and_then(Value::as_i64)
            .is_none_or(|exp| exp > 0 && exp <= now_ms);
        if !expired {
            continue;
        }
        match delete_github_op_payload(host, payload_id).await {
            Ok(()) => reclaimed += 1,
            Err(err) => host.log(
                "warn",
                &format!("failed to reclaim expired github payload '{payload_id}': {}", err.message),
            ),
        }
    }
    Ok(reclaimed)
}

pub(crate) async fn get_active_room<H: Host + ?Sized>(
    host: &H,
) -> Result<Option<String>, HostError> {
    get_kv(host, NS_UI_SELECTION, ACTIVE_ROOM_KEY).await
}

pub(crate) async fn set_active_room<H: Host + ?Sized>(
    host: &H,
    room_id: Option<&str>,
) -> Result<(), HostError> {
    let value = room_id.unwrap_or_default().to_owned();
    put_kv(host, NS_UI_SELECTION, ACTIVE_ROOM_KEY.to_owned(), &value).await
}
