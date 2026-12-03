use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::pack::{Header, MAX_SKILLS, Pack, invalid};

pub(crate) const GLOBAL: &str = "dyna_skills/global";
const HEADERS: &str = "header/";

pub(crate) fn pack_key(name: &str, root_only: bool) -> String {
    let audience = if root_only { "root" } else { "all" };
    format!("pack/{audience}/{name}")
}

fn storage_error(e: serde_json::Error) -> KernelError {
    KernelError::Serialization(e.to_string())
}

pub(crate) async fn headers(ctx: &Context, namespace: &str) -> Result<Vec<Header>, KernelError> {
    let req = KvListReq {
        namespace: namespace.into(),
        prefix: HEADERS.into(),
    };
    let res: KvListRes = ctx
        .call_service(services::STORAGE, "kv_list", Payload::json(&req)?)
        .await?
        .parse_json()?;
    res.entries
        .into_iter()
        .map(|entry| serde_json::from_value(entry.value).map_err(storage_error))
        .collect()
}

pub(crate) async fn get<T: DeserializeOwned>(
    ctx: &Context,
    namespace: &str,
    key: String,
) -> Result<Option<T>, KernelError> {
    let req = KvGetReq {
        namespace: namespace.into(),
        key,
    };
    let res: KvGetRes = ctx
        .call_service(services::STORAGE, "kv_get", Payload::json(&req)?)
        .await?
        .parse_json()?;
    res.value
        .map(serde_json::from_value)
        .transpose()
        .map_err(storage_error)
}

async fn put(
    ctx: &Context,
    namespace: &str,
    key: String,
    value: &impl Serialize,
) -> Result<(), KernelError> {
    let req = KvPutReq {
        namespace: namespace.into(),
        key,
        value: serde_json::to_value(value).map_err(storage_error)?,
    };
    ctx.call_service(services::STORAGE, "kv_put", Payload::json(&req)?)
        .await?;
    Ok(())
}

pub(crate) async fn save(
    ctx: &Context,
    namespace: &str,
    header: Header,
    pack: Pack,
) -> Result<(), KernelError> {
    let existing = headers(ctx, namespace).await?;
    if existing.len() >= MAX_SKILLS && !existing.iter().any(|h| h.name == header.name) {
        return Err(invalid("at most 32 saved skills per scope"));
    }
    put(
        ctx,
        namespace,
        pack_key(&header.name, header.root_only),
        &pack,
    )
    .await?;
    put(ctx, namespace, format!("{HEADERS}{}", header.name), &header).await
}

pub(crate) async fn remove(ctx: &Context, namespace: &str, name: &str) -> Result<(), KernelError> {
    for key in [
        format!("{HEADERS}{name}"),
        pack_key(name, false),
        pack_key(name, true),
    ] {
        let req = KvDeleteReq {
            namespace: namespace.into(),
            key,
        };
        ctx.call_service(services::STORAGE, "kv_delete", Payload::json(&req)?)
            .await?;
    }
    Ok(())
}
