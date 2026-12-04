use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::NAMESPACE;
use crate::models::Profile;
use crate::staged::StagedApiTurn;

const PROFILE_PREFIX: &str = "profile:";
const STAGED_TURN_PREFIX: &str = "staged_api_turn:";

fn profile_key(name: &str) -> String {
    format!("{PROFILE_PREFIX}{name}")
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: String,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key,
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value.map(decode).transpose()
}

async fn put_kv<H: Host + ?Sized, T: Serialize>(
    host: &H,
    key: String,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key,
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

async fn delete_kv<H: Host + ?Sized>(host: &H, key: String) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

pub(crate) async fn get_staged_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<StagedApiTurn>, HostError> {
    get_kv(host, format!("{STAGED_TURN_PREFIX}{session_id}")).await
}

pub(crate) async fn put_staged_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn: &StagedApiTurn,
) -> Result<(), HostError> {
    put_kv(host, format!("{STAGED_TURN_PREFIX}{session_id}"), turn).await
}

pub(crate) async fn get_profile<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<Option<Profile>, HostError> {
    get_kv(host, profile_key(name)).await
}

pub(crate) async fn put_profile<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
) -> Result<(), HostError> {
    put_kv(host, profile_key(&profile.name), profile).await
}

pub(crate) async fn delete_profile<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<(), HostError> {
    delete_kv(host, profile_key(name)).await
}

async fn list_kv<H: Host + ?Sized>(host: &H, prefix: &str) -> Result<Vec<KvEntry>, HostError> {
    let req = KvListReq {
        namespace: NAMESPACE.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    Ok(res.entries)
}

pub(crate) async fn list_profiles<H: Host + ?Sized>(host: &H) -> Result<Vec<Profile>, HostError> {
    let mut profiles: Vec<Profile> = list_kv(host, PROFILE_PREFIX)
        .await?
        .into_iter()
        .filter_map(|entry| decode(entry.value).ok())
        .collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(profiles)
}
