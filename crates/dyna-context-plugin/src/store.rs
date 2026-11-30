use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{ContextConfig, ProfileEntry};

pub(crate) const NAMESPACE: &str = "dyna_context";
pub(crate) const KEY_PROFILES: &str = "profiles";
pub(crate) const KEY_CONFIG: &str = "config";
const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) async fn load_profiles<H: Host + ?Sized>(host: &H) -> Vec<ProfileEntry> {
    get_kv::<H, Vec<ProfileEntry>>(host, KEY_PROFILES)
        .await
        .ok()
        .and_then(|(val, _)| val)
        .unwrap_or_default()
}

pub(crate) async fn save_profiles<H: Host + ?Sized>(
    host: &H,
    profiles: &[ProfileEntry],
) -> Result<(), HostError> {
    save_cas(host, KEY_PROFILES, profiles).await
}

pub(crate) async fn load_config<H: Host + ?Sized>(host: &H) -> ContextConfig {
    get_kv::<H, ContextConfig>(host, KEY_CONFIG)
        .await
        .ok()
        .and_then(|(val, _)| val)
        .unwrap_or_default()
}

pub(crate) async fn save_config<H: Host + ?Sized>(
    host: &H,
    config: &ContextConfig,
) -> Result<(), HostError> {
    save_cas(host, KEY_CONFIG, config).await
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: &str,
) -> Result<(Option<T>, u64), HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let parsed = match res.value {
        Some(value) => Some(
            serde_json::from_value(value)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))?,
        ),
        None => None,
    };
    Ok((parsed, res.version))
}

async fn save_cas<H: Host + ?Sized, T: Serialize + ?Sized>(
    host: &H,
    key: &str,
    value: &T,
) -> Result<(), HostError> {
    let encoded = encode(value)?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let req = KvGetReq {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
        };
        let current: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
        let op = KvBatchOp::Put {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
            value: encoded.clone(),
            expected_version: Some(current.version),
        };
        let res: KvBatchRes = call_json(
            host,
            services::STORAGE,
            "kv_batch",
            &KvBatchReq { ops: vec![op] },
        )
        .await?;
        if res.applied {
            return Ok(());
        }
    }
    Err(HostError::new(
        "cas_conflict",
        format!("saving {NAMESPACE}/{key} exceeded {MAX_CAS_ATTEMPTS} CAS attempts"),
    ))
}
