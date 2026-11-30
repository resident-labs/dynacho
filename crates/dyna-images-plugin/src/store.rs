use std::collections::BTreeMap;

use dyna_images_core::{
    BuildLease, HostBuildRecord, ImageFiles, ImageMeta, can_acquire_lease, host_build_key,
    is_lease_active,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Gate, Host, HostError, call_json, encode};
use crate::manifest::{
    BUILD_LOCK_PREFIX, KEY_BUILDS, KEY_DEFS, KEY_PENDING, NAMESPACE, build_lock_key, files_key,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingTarget {
    pub host_id: String,
    pub scope: String,
    pub name: String,
}

pub(crate) async fn get<H, T>(host: &H, key: &str) -> Result<Option<T>, HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|error| HostError::new("storage_decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn put<H, T>(host: &H, key: &str, value: &T) -> Result<(), HostError>
where
    H: Host + ?Sized,
    T: Serialize,
{
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

pub(crate) async fn delete<H: Host + ?Sized>(host: &H, key: &str) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

pub(crate) async fn load_defs<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, ImageMeta>, HostError> {
    Ok(get(host, KEY_DEFS).await?.unwrap_or_default())
}

pub(crate) async fn load_files<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    name: &str,
) -> Result<Option<ImageFiles>, HostError> {
    get(host, &files_key(scope, name)).await
}

pub(crate) async fn load_builds<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, HostBuildRecord>, HostError> {
    Ok(get(host, KEY_BUILDS).await?.unwrap_or_default())
}

pub(crate) async fn load_lease<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
) -> Result<Option<BuildLease>, HostError> {
    get(host, &build_lock_key(host_id)).await
}

pub(crate) async fn list_active_leases<H: Host + ?Sized>(
    host: &H,
    now_secs: u64,
) -> Result<Vec<BuildLease>, HostError> {
    let req = KvListReq {
        namespace: NAMESPACE.to_owned(),
        prefix: BUILD_LOCK_PREFIX.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut leases = Vec::new();
    for entry in res.entries {
        if let Ok(lease) = serde_json::from_value::<BuildLease>(entry.value)
            && is_lease_active(&lease, now_secs)
        {
            leases.push(lease);
        }
    }
    Ok(leases)
}

pub(crate) async fn acquire_host_lease<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    lease: &BuildLease,
) -> Result<bool, HostError> {
    let key = build_lock_key(&lease.host_id);
    let _hold = gate.hold().await;
    let existing = get::<H, BuildLease>(host, &key).await?;
    if !can_acquire_lease(existing.as_ref(), host.now_secs()) {
        return Ok(false);
    }
    put(host, &key, lease).await?;
    Ok(true)
}

pub(crate) async fn release_host_lease<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    host_id: &str,
    holder_id: &str,
) -> Result<(), HostError> {
    let key = build_lock_key(host_id);
    let _hold = gate.hold().await;
    match get::<H, BuildLease>(host, &key).await? {
        Some(current) if current.holder_id == holder_id => delete(host, &key).await,
        _ => Ok(()),
    }
}

pub(crate) async fn record_build<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    record: HostBuildRecord,
) -> Result<(), HostError> {
    let key = host_build_key(&record.host_id, &record.scope, &record.name);
    let _hold = gate.hold().await;
    let mut builds = load_builds(host).await?;
    builds.insert(key, record);
    put(host, KEY_BUILDS, &builds).await
}

pub(crate) async fn clear_build<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    host_id: &str,
    scope: &str,
    name: &str,
) -> Result<(), HostError> {
    let key = host_build_key(host_id, scope, name);
    let _hold = gate.hold().await;
    let mut builds = load_builds(host).await?;
    if builds.remove(&key).is_none() {
        return Ok(());
    }
    put(host, KEY_BUILDS, &builds).await
}

pub(crate) async fn enqueue_pending<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    target: PendingTarget,
) -> Result<(), HostError> {
    let _hold = gate.hold().await;
    let mut pending = get::<H, Vec<PendingTarget>>(host, KEY_PENDING)
        .await?
        .unwrap_or_default();
    if pending.contains(&target) {
        return Ok(());
    }
    pending.push(target);
    put(host, KEY_PENDING, &pending).await
}

pub(crate) async fn take_pending<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<Vec<PendingTarget>, HostError> {
    let _hold = gate.hold().await;
    let pending = get::<H, Vec<PendingTarget>>(host, KEY_PENDING)
        .await?
        .unwrap_or_default();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    put(host, KEY_PENDING, &Vec::<PendingTarget>::new()).await?;
    Ok(pending)
}
