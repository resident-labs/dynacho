use std::collections::HashMap;

use dyna_machines_contracts::{MachineProbe, MachineRecord, MachineView};
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::manifest::{MACHINE_KEY_PREFIX, PROBE_KEY_PREFIX, STORAGE, STORAGE_NAMESPACE};

pub(crate) fn machine_key(enrollment_id: &str) -> String {
    format!("{MACHINE_KEY_PREFIX}{enrollment_id}")
}

pub(crate) fn probe_key(enrollment_id: &str) -> String {
    format!("{PROBE_KEY_PREFIX}{enrollment_id}")
}

pub(crate) async fn get_machine(
    ctx: &Context,
    enrollment_id: &str,
) -> Result<Option<MachineRecord>, KernelError> {
    kv_get(ctx, &machine_key(enrollment_id)).await
}

pub(crate) async fn put_machine(
    ctx: &Context,
    record: &MachineRecord,
) -> Result<(), KernelError> {
    kv_put(ctx, &machine_key(&record.enrollment_id), record).await
}

pub(crate) async fn delete_machine(ctx: &Context, enrollment_id: &str) -> Result<(), KernelError> {
    kv_delete(ctx, &machine_key(enrollment_id)).await?;
    kv_delete(ctx, &probe_key(enrollment_id)).await
}

pub(crate) async fn get_probe(
    ctx: &Context,
    enrollment_id: &str,
) -> Result<Option<MachineProbe>, KernelError> {
    kv_get(ctx, &probe_key(enrollment_id)).await
}

pub(crate) async fn put_probe(
    ctx: &Context,
    enrollment_id: &str,
    probe: &MachineProbe,
) -> Result<(), KernelError> {
    kv_put(ctx, &probe_key(enrollment_id), probe).await
}

pub(crate) async fn get_machine_view(
    ctx: &Context,
    enrollment_id: &str,
) -> Result<Option<MachineView>, KernelError> {
    let Some(record) = get_machine(ctx, enrollment_id).await? else {
        return Ok(None);
    };
    let probe = get_probe(ctx, enrollment_id).await?;
    Ok(Some(MachineView { record, probe }))
}

pub(crate) async fn list_machine_views(ctx: &Context) -> Result<Vec<MachineView>, KernelError> {
    let records: Vec<(String, MachineRecord)> = kv_list(ctx, MACHINE_KEY_PREFIX).await?;
    let probes: Vec<(String, MachineProbe)> = kv_list(ctx, PROBE_KEY_PREFIX).await?;
    let mut probe_map: HashMap<String, MachineProbe> = probes
        .into_iter()
        .filter_map(|(key, probe)| {
            key.strip_prefix(PROBE_KEY_PREFIX)
                .map(|id| (id.to_owned(), probe))
        })
        .collect();
    let mut views: Vec<MachineView> = records
        .into_iter()
        .map(|(_, record)| {
            let probe = probe_map.remove(&record.enrollment_id);
            MachineView { record, probe }
        })
        .collect();
    views.sort_by(|a, b| {
        a.record
            .slug
            .cmp(&b.record.slug)
            .then_with(|| a.record.enrollment_id.cmp(&b.record.enrollment_id))
    });
    Ok(views)
}

async fn kv_get<T: DeserializeOwned>(ctx: &Context, key: &str) -> Result<Option<T>, KernelError> {
    let req = KvGetReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = ctx
        .call_service(STORAGE, "kv_get", Payload::json(&req)?)
        .await?
        .parse_json()?;
    res.value
        .map(|val| {
            serde_json::from_value(val).map_err(|err| KernelError::plugin("decode", err.to_string()))
        })
        .transpose()
}

async fn kv_put<T: Serialize>(ctx: &Context, key: &str, value: &T) -> Result<(), KernelError> {
    let encoded =
        serde_json::to_value(value).map_err(|err| KernelError::plugin("encode", err.to_string()))?;
    let req = KvPutReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: key.to_owned(),
        value: encoded,
    };
    let _ = ctx
        .call_service(STORAGE, "kv_put", Payload::json(&req)?)
        .await?;
    Ok(())
}

async fn kv_delete(ctx: &Context, key: &str) -> Result<(), KernelError> {
    let req = KvDeleteReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let _ = ctx
        .call_service(STORAGE, "kv_delete", Payload::json(&req)?)
        .await?;
    Ok(())
}

async fn kv_list<T: DeserializeOwned>(
    ctx: &Context,
    prefix: &str,
) -> Result<Vec<(String, T)>, KernelError> {
    let req = KvListReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = ctx
        .call_service(STORAGE, "kv_list", Payload::json(&req)?)
        .await?
        .parse_json()?;
    let mut items = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let parsed = serde_json::from_value::<T>(entry.value)
            .map_err(|err| KernelError::plugin("decode", err.to_string()))?;
        items.push((entry.key, parsed));
    }
    Ok(items)
}
