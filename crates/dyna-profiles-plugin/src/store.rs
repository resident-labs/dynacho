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

const PROFILE_PREFIX: &str = "profile:";
const ROOM_DEFAULT_PREFIX: &str = "room_default:";
const HOST_DEFAULT_KEY: &str = "host_default";

fn profile_key(name: &str) -> String {
    format!("{PROFILE_PREFIX}{name}")
}

fn room_default_key(room_id: &str) -> String {
    format!("{ROOM_DEFAULT_PREFIX}{room_id}")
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

pub(crate) async fn get_room_default<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<String>, HostError> {
    match get_kv(host, room_default_key(room_id)).await? {
        Some(profile) => Ok(Some(profile)),
        None => get_host_default(host).await,
    }
}

pub(crate) async fn own_room_defaults<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<(String, String)>, HostError> {
    Ok(list_kv(host, ROOM_DEFAULT_PREFIX)
        .await?
        .into_iter()
        .filter_map(|entry| {
            let room_id = entry.key.strip_prefix(ROOM_DEFAULT_PREFIX)?.to_owned();
            Some((room_id, entry.value.as_str()?.to_owned()))
        })
        .collect())
}

pub(crate) async fn rooms_defaulting_to<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<Vec<String>, HostError> {
    Ok(own_room_defaults(host)
        .await?
        .into_iter()
        .filter(|(_, name)| name == profile)
        .map(|(room_id, _)| room_id)
        .collect())
}

pub(crate) async fn put_room_default<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    profile: &str,
) -> Result<(), HostError> {
    put_kv(host, room_default_key(room_id), &profile).await
}

pub(crate) async fn delete_room_default<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<(), HostError> {
    delete_kv(host, room_default_key(room_id)).await
}

pub(crate) async fn get_host_default<H: Host + ?Sized>(
    host: &H,
) -> Result<Option<String>, HostError> {
    get_kv(host, HOST_DEFAULT_KEY.to_owned()).await
}

pub(crate) async fn put_host_default<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<(), HostError> {
    put_kv(host, HOST_DEFAULT_KEY.to_owned(), &profile).await
}

pub(crate) async fn delete_host_default<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    delete_kv(host, HOST_DEFAULT_KEY.to_owned()).await
}
