use std::collections::HashMap;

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

pub(crate) const PROFILE_PREFIX: &str = "profile:";
const CODEMODE_PREFIX: &str = "profile_codemode:";
const STAGED_TURN_PREFIX: &str = "staged_api_turn:";

fn profile_key(name: &str) -> String {
    format!("{PROFILE_PREFIX}{name}")
}

fn codemode_key(name: &str) -> String {
    format!("{CODEMODE_PREFIX}{name}")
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

pub(crate) async fn get_raw_profile<H: Host + ?Sized>(
    host: &H,
    key: &str,
) -> Result<Option<Value>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res.value)
}

pub(crate) async fn get_raw_codemode<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<Option<Value>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: codemode_key(name),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res.value)
}

pub(crate) async fn get_codemode_only<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<Option<bool>, HostError> {
    get_kv(host, codemode_key(name)).await
}

pub(crate) async fn put_codemode_only<H: Host + ?Sized>(
    host: &H,
    name: &str,
    codemode_only: bool,
) -> Result<(), HostError> {
    put_kv(host, codemode_key(name), &codemode_only).await
}

pub(crate) async fn delete_codemode_only<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<(), HostError> {
    delete_kv(host, codemode_key(name)).await
}

pub(crate) async fn get_profile<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<Option<Profile>, HostError> {
    let Some(mut profile): Option<Profile> = get_kv(host, profile_key(name)).await? else {
        return Ok(None);
    };
    if let Some(codemode_only) = get_codemode_only(host, &profile.name).await? {
        profile.codemode_only = codemode_only;
    }
    Ok(Some(profile))
}

pub(crate) async fn put_profile_record<H: Host + ?Sized>(
    host: &H,
    profile: &Profile,
) -> Result<(), HostError> {
    put_kv(host, profile_key(&profile.name), profile).await
}

pub(crate) async fn delete_profile<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<(), HostError> {
    delete_kv(host, profile_key(name)).await?;
    delete_codemode_only(host, name).await
}

async fn list_kv<H: Host + ?Sized>(host: &H, prefix: &str) -> Result<Vec<KvEntry>, HostError> {
    let req = KvListReq {
        namespace: NAMESPACE.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    Ok(res.entries)
}

pub(crate) async fn list_profile_entries<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<KvEntry>, HostError> {
    let mut entries = list_kv(host, PROFILE_PREFIX).await?;
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries)
}

pub(crate) async fn list_codemode_flags<H: Host + ?Sized>(
    host: &H,
) -> Result<HashMap<String, bool>, HostError> {
    let mut flags = HashMap::new();
    for entry in list_kv(host, CODEMODE_PREFIX).await? {
        if let Some(name) = entry.key.strip_prefix(CODEMODE_PREFIX)
            && let Ok(flag) = decode::<bool>(entry.value)
        {
            flags.insert(name.to_owned(), flag);
        }
    }
    Ok(flags)
}

pub(crate) async fn list_profiles<H: Host + ?Sized>(host: &H) -> Result<Vec<Profile>, HostError> {
    let flags = list_codemode_flags(host).await?;
    let mut profiles: Vec<Profile> = list_kv(host, PROFILE_PREFIX)
        .await?
        .into_iter()
        .filter_map(|entry| decode::<Profile>(entry.value).ok())
        .map(|mut profile| {
            if let Some(&flag) = flags.get(&profile.name) {
                profile.codemode_only = flag;
            }
            profile
        })
        .collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(profiles)
}
