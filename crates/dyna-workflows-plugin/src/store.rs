use dyna_workflows_core::{
    ServiceEventRow, WorkflowMergeRecord, WorkflowRunRecord, WorkflowSettings, WorkflowStepRecord,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, encode};

pub(crate) const NS_RUNS: &str = "dyna.workflows.runs";
pub(crate) const NS_SCRIPTS: &str = "dyna.workflows.scripts";
pub(crate) const NS_STEPS: &str = "dyna.workflows.steps";
pub(crate) const NS_MERGES: &str = "dyna.workflows.merges";
pub(crate) const NS_INDEX: &str = "dyna.workflows.index";
pub(crate) const NS_SETTINGS: &str = "dyna.workflows.settings";
pub(crate) const NS_SERVICE_QUEUE: &str = "dyna.workflows.service_queue";

pub(crate) const MAX_CAS_ATTEMPTS: usize = 8;
pub(crate) const MAX_ROOM_RUN_LIST: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkerBinding {
    pub run_id: String,
    pub step_key: String,
    pub room_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServiceQueueState {
    #[serde(default)]
    pub next_row_id: i64,
    #[serde(default)]
    pub rows: Vec<ServiceEventRow>,
}

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

pub(crate) fn is_cas_conflict(err: &HostError) -> bool {
    err.code == "cas_conflict"
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
}

pub(crate) fn run_key(run_id: &str) -> String {
    format!("run:{run_id}")
}

pub(crate) fn script_key(run_id: &str, version: u32) -> String {
    format!("script:{run_id}:{version}")
}

pub(crate) fn step_key(run_id: &str, key: &str) -> String {
    format!("step:{run_id}:{key}")
}

pub(crate) fn step_prefix(run_id: &str) -> String {
    format!("step:{run_id}:")
}

pub(crate) fn merge_key(run_id: &str) -> String {
    format!("merge:{run_id}")
}

pub(crate) fn room_index_key(room_id: &str) -> String {
    format!("room:{room_id}")
}

pub(crate) fn session_index_key(session_id: &str) -> String {
    format!("session:{session_id}")
}

pub(crate) fn worker_index_key(worker_session_id: &str) -> String {
    format!("worker:{worker_session_id}")
}

pub(crate) fn sub_index_key(sub_id: &str) -> String {
    format!("sub:{sub_id}")
}

pub(crate) fn generate_id(prefix: &str) -> Result<String, HostError> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|err| HostError::new("rng_failed", err.to_string()))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(prefix.len() + 1 + bytes.len() * 2);
    out.push_str(prefix);
    out.push('_');
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

pub(crate) fn short_run_suffix(run_id: &str) -> String {
    let raw = run_id.rsplit('_').next().unwrap_or(run_id);
    raw.chars().take(6).collect()
}

pub(crate) async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<Versioned<T>>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(val) => {
            let parsed = serde_json::from_value(val)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))?;
            Ok(Some(Versioned {
                value: parsed,
                version: res.version,
            }))
        }
        None => Ok(None),
    }
}

pub(crate) async fn list_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    prefix: &str,
) -> Result<Vec<KvEntry>, HostError> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    Ok(res.entries)
}

pub(crate) fn put_op<T: Serialize>(
    namespace: &str,
    key: String,
    value: &T,
    expected_version: Option<u64>,
) -> Result<KvBatchOp, HostError> {
    Ok(KvBatchOp::Put {
        namespace: namespace.to_owned(),
        key,
        value: encode(value)?,
        expected_version,
    })
}

pub(crate) fn delete_op(
    namespace: &str,
    key: String,
    expected_version: Option<u64>,
) -> KvBatchOp {
    KvBatchOp::Delete {
        namespace: namespace.to_owned(),
        key,
        expected_version,
    }
}

pub(crate) async fn commit_batch<H: Host + ?Sized>(
    host: &H,
    ops: Vec<KvBatchOp>,
) -> Result<Vec<u64>, HostError> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let res: KvBatchRes =
        call_json(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
    if !res.applied {
        return Err(HostError::new("cas_conflict", "storage kv_batch CAS conflict"));
    }
    Ok(res.versions)
}

pub(crate) async fn create_run<H: Host + ?Sized>(
    host: &H,
    run: &WorkflowRunRecord,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_idx = get_vec_index(host, &room_index_key(&run.room_id)).await?;
        room_idx.value.retain(|id| id != &run.id);
        room_idx.value.insert(0, run.id.clone());
        room_idx.value.truncate(MAX_ROOM_RUN_LIST);
        let mut rooms_idx = get_vec_index(host, "rooms").await?;
        if !rooms_idx.value.iter().any(|id| id == &run.room_id) {
            rooms_idx.value.push(run.room_id.clone());
        }
        let mut ops = vec![
            put_op(NS_RUNS, run_key(&run.id), run, Some(0))?,
            put_op(
                NS_SCRIPTS,
                script_key(&run.id, run.version),
                &run.script,
                Some(0),
            )?,
            put_op(
                NS_INDEX,
                room_index_key(&run.room_id),
                &room_idx.value,
                Some(room_idx.version),
            )?,
            put_op(
                NS_INDEX,
                "rooms".to_owned(),
                &rooms_idx.value,
                Some(rooms_idx.version),
            )?,
        ];
        if !run.session_id.is_empty() {
            ops.push(put_op(
                NS_INDEX,
                session_index_key(&run.session_id),
                &run.id,
                None,
            )?);
        }
        if !run.subscription_id.is_empty() {
            ops.push(put_op(
                NS_INDEX,
                sub_index_key(&run.subscription_id),
                &run.id,
                None,
            )?);
        }
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("create_run"))
}

pub(crate) async fn get_run<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
) -> Result<Option<Versioned<WorkflowRunRecord>>, HostError> {
    get_kv(host, NS_RUNS, &run_key(run_id)).await
}

pub(crate) async fn update_run<H, F>(
    host: &H,
    run_id: &str,
    mut mutate: F,
) -> Result<WorkflowRunRecord, HostError>
where
    H: Host + ?Sized,
    F: FnMut(&mut WorkflowRunRecord) -> Result<(), HostError>,
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut run_v = get_run(host, run_id)
            .await?
            .ok_or_else(|| HostError::new("not_found", format!("workflow run '{run_id}' not found")))?;
        mutate(&mut run_v.value)?;
        let op = put_op(NS_RUNS, run_key(run_id), &run_v.value, Some(run_v.version))?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(run_v.value),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("update_run"))
}

pub(crate) async fn put_script_version<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    version: u32,
    script: &str,
) -> Result<(), HostError> {
    let op = put_op(NS_SCRIPTS, script_key(run_id, version), &script, None)?;
    commit_batch(host, vec![op]).await?;
    Ok(())
}

pub(crate) async fn get_run_by_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    Ok(get_kv::<H, String>(host, NS_INDEX, &session_index_key(session_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn get_run_by_sub<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Option<String>, HostError> {
    Ok(get_kv::<H, String>(host, NS_INDEX, &sub_index_key(sub_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn list_indexed_rooms<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<String>, HostError> {
    Ok(get_vec_index(host, "rooms").await?.value)
}

pub(crate) async fn list_room_run_ids<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<String>, HostError> {
    Ok(get_vec_index(host, &room_index_key(room_id)).await?.value)
}

pub(crate) async fn get_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    key: &str,
) -> Result<Option<Versioned<WorkflowStepRecord>>, HostError> {
    get_kv(host, NS_STEPS, &step_key(run_id, key)).await
}

pub(crate) async fn put_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    step: &WorkflowStepRecord,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let existing = get_step(host, run_id, &step.key).await?;
        let expected = existing.map_or(0, |v| v.version);
        let op = put_op(NS_STEPS, step_key(run_id, &step.key), step, Some(expected))?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("put_step"))
}

pub(crate) async fn update_step<H, F>(
    host: &H,
    run_id: &str,
    key: &str,
    mut mutate: F,
) -> Result<Option<WorkflowStepRecord>, HostError>
where
    H: Host + ?Sized,
    F: FnMut(&mut WorkflowStepRecord),
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(mut step_v) = get_step(host, run_id, key).await? else {
            return Ok(None);
        };
        mutate(&mut step_v.value);
        let op = put_op(
            NS_STEPS,
            step_key(run_id, key),
            &step_v.value,
            Some(step_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(Some(step_v.value)),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("update_step"))
}

pub(crate) async fn delete_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    key: &str,
) -> Result<(), HostError> {
    let op = delete_op(NS_STEPS, step_key(run_id, key), None);
    commit_batch(host, vec![op]).await?;
    Ok(())
}

pub(crate) async fn list_run_steps<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
) -> Result<Vec<WorkflowStepRecord>, HostError> {
    let entries = list_kv(host, NS_STEPS, &step_prefix(run_id)).await?;
    let mut steps = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Ok(step) = serde_json::from_value::<WorkflowStepRecord>(entry.value) {
            steps.push(step);
        }
    }
    steps.sort_by(|a, b| a.started_at_ms.cmp(&b.started_at_ms).then(a.key.cmp(&b.key)));
    Ok(steps)
}

pub(crate) async fn put_worker_binding<H: Host + ?Sized>(
    host: &H,
    worker_session_id: &str,
    binding: &WorkerBinding,
) -> Result<(), HostError> {
    let op = put_op(NS_INDEX, worker_index_key(worker_session_id), binding, None)?;
    commit_batch(host, vec![op]).await?;
    Ok(())
}

pub(crate) async fn get_worker_binding<H: Host + ?Sized>(
    host: &H,
    worker_session_id: &str,
) -> Result<Option<WorkerBinding>, HostError> {
    Ok(
        get_kv::<H, WorkerBinding>(host, NS_INDEX, &worker_index_key(worker_session_id))
            .await?
            .map(|v| v.value),
    )
}

pub(crate) async fn delete_worker_binding<H: Host + ?Sized>(
    host: &H,
    worker_session_id: &str,
) -> Result<(), HostError> {
    let op = delete_op(NS_INDEX, worker_index_key(worker_session_id), None);
    commit_batch(host, vec![op]).await?;
    Ok(())
}

pub(crate) async fn put_merge<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    record: &WorkflowMergeRecord,
) -> Result<(), HostError> {
    let op = put_op(NS_MERGES, merge_key(run_id), record, None)?;
    commit_batch(host, vec![op]).await?;
    Ok(())
}

pub(crate) async fn get_merge<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
) -> Result<Option<WorkflowMergeRecord>, HostError> {
    Ok(get_kv::<H, WorkflowMergeRecord>(host, NS_MERGES, &merge_key(run_id))
        .await?
        .map(|v| v.value))
}

pub(crate) async fn get_room_settings<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<WorkflowSettings, HostError> {
    Ok(
        get_kv::<H, WorkflowSettings>(host, NS_SETTINGS, &room_index_key(room_id))
            .await?
            .map(|v| v.value)
            .unwrap_or_default(),
    )
}

pub(crate) async fn get_global_settings<H: Host + ?Sized>(
    host: &H,
) -> Result<WorkflowSettings, HostError> {
    Ok(get_kv::<H, WorkflowSettings>(host, NS_SETTINGS, "global")
        .await?
        .map(|v| v.value)
        .unwrap_or_default())
}

pub(crate) async fn put_room_settings<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    settings: &WorkflowSettings,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let existing =
            get_kv::<H, WorkflowSettings>(host, NS_SETTINGS, &room_index_key(room_id)).await?;
        let expected = existing.map_or(0, |v| v.version);
        let op = put_op(
            NS_SETTINGS,
            room_index_key(room_id),
            settings,
            Some(expected),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("put_room_settings"))
}

pub(crate) async fn get_service_queue<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Versioned<ServiceQueueState>, HostError> {
    match get_kv::<H, ServiceQueueState>(host, NS_SERVICE_QUEUE, &sub_index_key(sub_id)).await? {
        Some(v) => Ok(v),
        None => Ok(Versioned {
            value: ServiceQueueState::default(),
            version: 0,
        }),
    }
}

pub(crate) async fn update_service_queue<H, T, F>(
    host: &H,
    sub_id: &str,
    mut mutate: F,
) -> Result<T, HostError>
where
    H: Host + ?Sized,
    F: FnMut(&mut ServiceQueueState) -> T,
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut q_v = get_service_queue(host, sub_id).await?;
        let out = mutate(&mut q_v.value);
        let op = put_op(
            NS_SERVICE_QUEUE,
            sub_index_key(sub_id),
            &q_v.value,
            Some(q_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(out),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("update_service_queue"))
}

async fn get_vec_index<H: Host + ?Sized>(
    host: &H,
    key: &str,
) -> Result<Versioned<Vec<String>>, HostError> {
    match get_kv::<H, Vec<String>>(host, NS_INDEX, key).await? {
        Some(v) => Ok(v),
        None => Ok(Versioned {
            value: Vec::new(),
            version: 0,
        }),
    }
}
