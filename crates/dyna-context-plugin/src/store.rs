use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{ContextConfig, ProfileEntry};

pub(crate) const NAMESPACE: &str = "dyna_context";
pub(crate) const KEY_PROFILES: &str = "profiles";
pub(crate) const KEY_CONFIG: &str = "config";

pub(crate) async fn load_profiles<H: Host + ?Sized>(host: &H) -> Vec<ProfileEntry> {
    get_kv::<H, Vec<ProfileEntry>>(host, KEY_PROFILES)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn save_profiles<H: Host + ?Sized>(
    host: &H,
    profiles: &[ProfileEntry],
) -> Result<(), HostError> {
    save_kv(host, KEY_PROFILES, profiles).await
}

pub(crate) async fn load_config<H: Host + ?Sized>(host: &H) -> ContextConfig {
    get_kv::<H, ContextConfig>(host, KEY_CONFIG)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub(crate) async fn save_config<H: Host + ?Sized>(
    host: &H,
    config: &ContextConfig,
) -> Result<(), HostError> {
    save_kv(host, KEY_CONFIG, config).await
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|err| HostError::new("storage_decode", err.to_string())),
        None => Ok(None),
    }
}

async fn save_kv<H: Host + ?Sized, T: Serialize + ?Sized>(
    host: &H,
    key: &str,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}
