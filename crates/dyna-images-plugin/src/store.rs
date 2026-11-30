use std::collections::BTreeMap;

use dyna_images_core::{
    BuildLease, HostBuildRecord, ImageFiles, ImageMeta, can_acquire_lease, host_build_key,
    is_lease_active,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{
    BUILD_LOCK_PREFIX, KEY_BUILDS, KEY_DEFS, KEY_PENDING, NAMESPACE, build_lock_key, files_key,
};

pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingTarget {
    pub host_id: String,
    pub scope: String,
    pub name: String,
}

pub(crate) async fn get_versioned<H, T>(host: &H, key: &str) -> Result<(Option<T>, u64), HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let value = res
        .value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|error| HostError::new("storage_decode", error.to_string()))
        })
        .transpose()?;
    Ok((value, res.version))
}

pub(crate) fn put_op<T: Serialize>(
    key: String,
    value: &T,
    expected_version: Option<u64>,
) -> Result<KvBatchOp, HostError> {
    Ok(KvBatchOp::Put {
        namespace: NAMESPACE.to_owned(),
        key,
        value: encode(value)?,
        expected_version,
    })
}

pub(crate) fn delete_op(key: String, expected_version: Option<u64>) -> KvBatchOp {
    KvBatchOp::Delete {
        namespace: NAMESPACE.to_owned(),
        key,
        expected_version,
    }
}

pub(crate) async fn cas_batch<H: Host + ?Sized>(
    host: &H,
    ops: Vec<KvBatchOp>,
) -> Result<bool, HostError> {
    let req = KvBatchReq { ops };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("dyna.images.{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
}

pub(crate) async fn load_defs<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, ImageMeta>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_DEFS).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_files<H: Host + ?Sized>(
    host: &H,
    scope: &str,
    name: &str,
) -> Result<Option<ImageFiles>, HostError> {
    Ok(get_versioned(host, &files_key(scope, name)).await?.0)
}

pub(crate) async fn load_builds<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, HostBuildRecord>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_BUILDS).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_lease<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
) -> Result<(Option<BuildLease>, u64), HostError> {
    get_versioned(host, &build_lock_key(host_id)).await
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
    lease: &BuildLease,
) -> Result<bool, HostError> {
    let key = build_lock_key(&lease.host_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (existing, ver) = get_versioned::<H, BuildLease>(host, &key).await?;
        if !can_acquire_lease(existing.as_ref(), host.now_secs()) {
            return Ok(false);
        }
        let op = put_op(key.clone(), lease, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(true);
        }
    }
    Err(cas_exhausted("acquire_host_lease"))
}

pub(crate) async fn release_host_lease<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    holder_id: &str,
) -> Result<(), HostError> {
    let key = build_lock_key(host_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (existing, ver) = get_versioned::<H, BuildLease>(host, &key).await?;
        let Some(current) = existing else {
            return Ok(());
        };
        if current.holder_id != holder_id {
            return Ok(());
        }
        let op = delete_op(key.clone(), Some(ver));
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("release_host_lease"))
}

pub(crate) async fn record_build<H: Host + ?Sized>(
    host: &H,
    record: HostBuildRecord,
) -> Result<(), HostError> {
    let key = host_build_key(&record.host_id, &record.scope, &record.name);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut builds, ver) = load_builds(host).await?;
        builds.insert(key.clone(), record.clone());
        let op = put_op(KEY_BUILDS.to_owned(), &builds, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("record_build"))
}

pub(crate) async fn clear_build<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    scope: &str,
    name: &str,
) -> Result<(), HostError> {
    let key = host_build_key(host_id, scope, name);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut builds, ver) = load_builds(host).await?;
        if builds.remove(&key).is_none() {
            return Ok(());
        }
        let op = put_op(KEY_BUILDS.to_owned(), &builds, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("clear_build"))
}

pub(crate) async fn enqueue_pending<H: Host + ?Sized>(
    host: &H,
    target: PendingTarget,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (existing, ver) = get_versioned::<H, Vec<PendingTarget>>(host, KEY_PENDING).await?;
        let mut pending = existing.unwrap_or_default();
        if pending.contains(&target) {
            return Ok(());
        }
        pending.push(target.clone());
        let op = put_op(KEY_PENDING.to_owned(), &pending, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("enqueue_pending"))
}

pub(crate) async fn take_pending<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<PendingTarget>, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (existing, ver) = get_versioned::<H, Vec<PendingTarget>>(host, KEY_PENDING).await?;
        let pending = existing.unwrap_or_default();
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let op = put_op(
            KEY_PENDING.to_owned(),
            &Vec::<PendingTarget>::new(),
            Some(ver),
        )?;
        if cas_batch(host, vec![op]).await? {
            return Ok(pending);
        }
    }
    Err(cas_exhausted("take_pending"))
}
