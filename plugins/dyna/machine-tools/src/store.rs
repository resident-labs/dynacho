use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::json;

use crate::manifest::{STORAGE_NAMESPACE, STORAGE_SERVICE};

const ELIG_PREFIX: &str = "elig:";

pub(crate) fn validate_key_part(field: &str, raw: &str) -> Result<String, KernelError> {
    let val = raw.trim();
    if val.is_empty()
        || val.len() > 128
        || val.contains(':')
        || val.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(KernelError::plugin(
            "invalid_args",
            format!("invalid {field}"),
        ));
    }
    Ok(val.to_owned())
}

fn elig_key(room_id: &str, enrollment_id: &str) -> String {
    format!("{ELIG_PREFIX}{room_id}:{enrollment_id}")
}

fn room_prefix(room_id: &str) -> String {
    format!("{ELIG_PREFIX}{room_id}:")
}

pub(crate) async fn set_eligibility(
    ctx: &Context,
    room_id: &str,
    enrollment_id: &str,
    eligible: bool,
) -> Result<(), KernelError> {
    let key = elig_key(room_id, enrollment_id);
    if eligible {
        let req = KvPutReq {
            namespace: STORAGE_NAMESPACE.to_owned(),
            key,
            value: json!(true),
        };
        ctx.call_service(STORAGE_SERVICE, "kv_put", Payload::json(&req)?)
            .await?;
    } else {
        let req = KvDeleteReq {
            namespace: STORAGE_NAMESPACE.to_owned(),
            key,
        };
        ctx.call_service(STORAGE_SERVICE, "kv_delete", Payload::json(&req)?)
            .await?;
    }
    Ok(())
}

pub(crate) async fn is_eligible(
    ctx: &Context,
    room_id: &str,
    enrollment_id: &str,
) -> Result<bool, KernelError> {
    let req = KvGetReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: elig_key(room_id, enrollment_id),
    };
    let res: KvGetRes = ctx
        .call_service(STORAGE_SERVICE, "kv_get", Payload::json(&req)?)
        .await?
        .parse_json()?;
    Ok(res.value.and_then(|v| v.as_bool()).unwrap_or(false))
}

pub(crate) async fn list_eligible(
    ctx: &Context,
    room_id: &str,
) -> Result<Vec<String>, KernelError> {
    let prefix = room_prefix(room_id);
    let req = KvListReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        prefix: prefix.clone(),
    };
    let res: KvListRes = ctx
        .call_service(STORAGE_SERVICE, "kv_list", Payload::json(&req)?)
        .await?
        .parse_json()?;
    let mut ids: Vec<String> = res
        .entries
        .into_iter()
        .filter(|entry| entry.value.as_bool() == Some(true))
        .filter_map(|entry| entry.key.strip_prefix(&prefix).map(str::to_owned))
        .collect();
    ids.sort();
    Ok(ids)
}
