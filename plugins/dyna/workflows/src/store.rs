use std::collections::BTreeMap;

use dyna_workflows_core::{
    ServiceEventRow, WorkflowMergeRecord, WorkflowRunRecord, WorkflowSettings, WorkflowState,
    WorkflowStepRecord,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};

pub(crate) const NS_RUNS: &str = "dyna.workflows.runs";
pub(crate) const NS_STEPS: &str = "dyna.workflows.steps";
pub(crate) const NS_MERGES: &str = "dyna.workflows.merges";
pub(crate) const NS_INDEX: &str = "dyna.workflows.index";
pub(crate) const NS_SETTINGS: &str = "dyna.workflows.settings";
pub(crate) const NS_SERVICE_QUEUE: &str = "dyna.workflows.service_queue";
pub(crate) const NS_WFQ_EVENTS: &str = "dyna.workflows.wfq";
pub(crate) const NS_WFQ_CONSUMED: &str = "dyna.workflows.wfq_consumed";
pub(crate) const SINK_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const CONSUMED_EXTRA_TTL_MS: i64 = 24 * 60 * 60 * 1000;

pub(crate) const MAX_ROOM_RUN_LIST: usize = 100;
const RUN_PREFIX: &str = "run:";
const WORKER_PREFIX: &str = "worker:";
const ROOMS_KEY: &str = "rooms";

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

pub(crate) fn run_key(run_id: &str) -> String {
    format!("{RUN_PREFIX}{run_id}")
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
    format!("{WORKER_PREFIX}{worker_session_id}")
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
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))
        })
        .transpose()
}

async fn put_kv<H: Host + ?Sized, T: Serialize>(
    host: &H,
    namespace: &str,
    key: String,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key,
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

async fn delete_kv<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    key: String,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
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

async fn put_run<H: Host + ?Sized>(host: &H, run: &WorkflowRunRecord) -> Result<(), HostError> {
    put_kv(host, NS_RUNS, run_key(&run.id), run).await
}

pub(crate) async fn create_run<H: Host + ?Sized>(
    host: &H,
    run: &WorkflowRunRecord,
    max_running: u32,
) -> Result<(), HostError> {
    let _hold = host.gate().hold().await;
    if max_running > 0 {
        let running = count_running_in_room(host, &run.room_id).await?;
        if running >= max_running {
            return Err(HostError::new(
                "limit_reached",
                format!("room already has {running} running workflows (limit {max_running})"),
            ));
        }
    }
    put_run(host, run).await?;
    let mut room_ids = get_vec_index(host, &room_index_key(&run.room_id)).await?;
    room_ids.retain(|id| id != &run.id);
    room_ids.insert(0, run.id.clone());
    room_ids.truncate(MAX_ROOM_RUN_LIST);
    put_kv(host, NS_INDEX, room_index_key(&run.room_id), &room_ids).await?;
    let mut rooms = get_vec_index(host, ROOMS_KEY).await?;
    if !rooms.iter().any(|id| id == &run.room_id) {
        rooms.push(run.room_id.clone());
        put_kv(host, NS_INDEX, ROOMS_KEY.to_owned(), &rooms).await?;
    }
    if !run.session_id.is_empty() {
        put_session_index(host, &run.session_id, &run.id).await?;
    }
    if !run.subscription_id.is_empty() {
        put_kv(host, NS_INDEX, sub_index_key(&run.subscription_id), &run.id).await?;
    }
    Ok(())
}

async fn count_running_in_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<u32, HostError> {
    let mut running = 0u32;
    for id in get_vec_index(host, &room_index_key(room_id)).await? {
        if get_run(host, &id)
            .await?
            .is_some_and(|run| run.state == WorkflowState::Running)
        {
            running = running.saturating_add(1);
        }
    }
    Ok(running)
}

pub(crate) async fn put_session_index<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    run_id: &str,
) -> Result<(), HostError> {
    put_kv(host, NS_INDEX, session_index_key(session_id), &run_id).await
}

pub(crate) async fn get_run<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
) -> Result<Option<WorkflowRunRecord>, HostError> {
    get_kv(host, NS_RUNS, &run_key(run_id)).await
}

pub(crate) async fn update_run<H, F>(
    host: &H,
    run_id: &str,
    mutate: F,
) -> Result<WorkflowRunRecord, HostError>
where
    H: Host + ?Sized,
    F: FnOnce(&mut WorkflowRunRecord) -> Result<(), HostError>,
{
    let _hold = host.gate().hold().await;
    let mut run = get_run(host, run_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("workflow run '{run_id}' not found")))?;
    mutate(&mut run)?;
    put_run(host, &run).await?;
    Ok(run)
}

pub(crate) async fn get_run_by_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    get_kv(host, NS_INDEX, &session_index_key(session_id)).await
}

pub(crate) async fn get_run_by_sub<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<Option<String>, HostError> {
    get_kv(host, NS_INDEX, &sub_index_key(sub_id)).await
}

pub(crate) async fn list_indexed_rooms<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<String>, HostError> {
    get_vec_index(host, ROOMS_KEY).await
}

pub(crate) async fn list_room_run_ids<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<String>, HostError> {
    get_vec_index(host, &room_index_key(room_id)).await
}

pub(crate) async fn get_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    key: &str,
) -> Result<Option<WorkflowStepRecord>, HostError> {
    get_kv(host, NS_STEPS, &step_key(run_id, key)).await
}

pub(crate) async fn put_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    step: &WorkflowStepRecord,
) -> Result<(), HostError> {
    let _hold = host.gate().hold().await;
    put_kv(host, NS_STEPS, step_key(run_id, &step.key), step).await
}

pub(crate) async fn update_step<H, F>(
    host: &H,
    run_id: &str,
    key: &str,
    mutate: F,
) -> Result<Option<WorkflowStepRecord>, HostError>
where
    H: Host + ?Sized,
    F: FnOnce(&mut WorkflowStepRecord),
{
    let _hold = host.gate().hold().await;
    let Some(mut step) = get_step(host, run_id, key).await? else {
        return Ok(None);
    };
    mutate(&mut step);
    put_kv(host, NS_STEPS, step_key(run_id, key), &step).await?;
    Ok(Some(step))
}

pub(crate) async fn delete_step<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
    key: &str,
) -> Result<(), HostError> {
    delete_kv(host, NS_STEPS, step_key(run_id, key)).await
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
    put_kv(host, NS_INDEX, worker_index_key(worker_session_id), binding).await
}

pub(crate) async fn get_worker_binding<H: Host + ?Sized>(
    host: &H,
    worker_session_id: &str,
) -> Result<Option<WorkerBinding>, HostError> {
    get_kv(host, NS_INDEX, &worker_index_key(worker_session_id)).await
}

pub(crate) async fn delete_worker_binding<H: Host + ?Sized>(
    host: &H,
    worker_session_id: &str,
) -> Result<(), HostError> {
    delete_kv(host, NS_INDEX, worker_index_key(worker_session_id)).await
}

pub(crate) async fn get_merge<H: Host + ?Sized>(
    host: &H,
    run_id: &str,
) -> Result<Option<WorkflowMergeRecord>, HostError> {
    get_kv(host, NS_MERGES, &merge_key(run_id)).await
}

pub(crate) async fn get_room_settings<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<WorkflowSettings, HostError> {
    Ok(get_kv(host, NS_SETTINGS, &room_index_key(room_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn get_global_settings<H: Host + ?Sized>(
    host: &H,
) -> Result<WorkflowSettings, HostError> {
    Ok(get_kv(host, NS_SETTINGS, "global").await?.unwrap_or_default())
}

pub(crate) async fn put_room_settings<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    settings: &WorkflowSettings,
) -> Result<(), HostError> {
    put_kv(host, NS_SETTINGS, room_index_key(room_id), settings).await
}

pub(crate) async fn get_service_queue<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
) -> Result<ServiceQueueState, HostError> {
    Ok(get_kv(host, NS_SERVICE_QUEUE, &sub_index_key(sub_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn update_service_queue<H, T, F>(
    host: &H,
    sub_id: &str,
    mutate: F,
) -> Result<T, HostError>
where
    H: Host + ?Sized,
    F: FnOnce(&mut ServiceQueueState) -> T,
{
    let _hold = host.gate().hold().await;
    let mut queue = get_service_queue(host, sub_id).await?;
    let out = mutate(&mut queue);
    put_kv(host, NS_SERVICE_QUEUE, sub_index_key(sub_id), &queue).await?;
    Ok(out)
}

async fn get_vec_index<H: Host + ?Sized>(host: &H, key: &str) -> Result<Vec<String>, HostError> {
    Ok(get_kv(host, NS_INDEX, key).await?.unwrap_or_default())
}

async fn list_runs<H: Host + ?Sized>(host: &H) -> Result<Vec<WorkflowRunRecord>, HostError> {
    let mut runs = Vec::new();
    for entry in list_kv(host, NS_RUNS, RUN_PREFIX).await? {
        match decode(entry.value) {
            Ok(run) => runs.push(run),
            Err(err) => host.log(
                "warn",
                &format!("skipping undecodable workflow run {}: {}", entry.key, err.message),
            ),
        }
    }
    Ok(runs)
}

async fn put_index_if_changed<H: Host + ?Sized>(
    host: &H,
    key: String,
    ids: &[String],
) -> Result<(), HostError> {
    let current: Option<Vec<String>> = get_kv(host, NS_INDEX, &key).await?;
    if current.as_deref() != Some(ids) {
        put_kv(host, NS_INDEX, key, &ids).await?;
    }
    Ok(())
}

pub(crate) async fn reconcile_runs<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<WorkflowRunRecord>, HostError> {
    let _hold = host.gate().hold().await;
    let mut runs = list_runs(host).await?;
    runs.sort_by(|a, b| a.started_at_ms.cmp(&b.started_at_ms).then(a.id.cmp(&b.id)));
    let mut by_room: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for run in &mut runs {
        if run.state == WorkflowState::Running && run.session_id.is_empty() {
            run.state = WorkflowState::Failed;
            run.error = "the run was interrupted before its session started".to_owned();
            run.ended_at_ms = Some(host.now_ms());
            put_run(host, run).await?;
        }
        by_room
            .entry(run.room_id.clone())
            .or_default()
            .push(run.id.clone());
        restore_run_indexes(host, run).await?;
    }
    let mut rooms = Vec::with_capacity(by_room.len());
    for (room_id, mut ids) in by_room {
        ids.reverse();
        ids.truncate(MAX_ROOM_RUN_LIST);
        put_index_if_changed(host, room_index_key(&room_id), &ids).await?;
        rooms.push(room_id);
    }
    put_index_if_changed(host, ROOMS_KEY.to_owned(), &rooms).await?;
    sweep_dead_worker_bindings(host).await?;
    Ok(runs)
}

async fn restore_run_indexes<H: Host + ?Sized>(
    host: &H,
    run: &WorkflowRunRecord,
) -> Result<(), HostError> {
    if !run.session_id.is_empty() && get_run_by_session(host, &run.session_id).await?.is_none() {
        put_session_index(host, &run.session_id, &run.id).await?;
    }
    if !run.subscription_id.is_empty()
        && get_run_by_sub(host, &run.subscription_id).await?.is_none()
    {
        put_kv(host, NS_INDEX, sub_index_key(&run.subscription_id), &run.id).await?;
    }
    Ok(())
}

async fn sweep_dead_worker_bindings<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    for entry in list_kv(host, NS_INDEX, WORKER_PREFIX).await? {
        let Ok(binding) = decode::<WorkerBinding>(entry.value) else {
            continue;
        };
        let live = get_step(host, &binding.run_id, &binding.step_key)
            .await?
            .is_some_and(|step| step.state == dyna_workflows_core::StepState::Running);
        if !live {
            delete_kv(host, NS_INDEX, entry.key).await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WfqEventRecord {
    pub key: String,
    pub event: Value,
    pub latest: bool,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsumedMarker {
    expires_at_ms: i64,
}

pub(crate) fn wfq_event_key(sub_id: &str, tx_id: &str) -> String {
    format!("wfq/{sub_id}/{tx_id}")
}

pub(crate) fn wfq_consumed_key(sub_id: &str, tx_id: &str) -> String {
    format!("consumed/{sub_id}/{tx_id}")
}

pub(crate) async fn put_wfq_event<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    record: &WfqEventRecord,
) -> Result<(), HostError> {
    put_kv(host, NS_WFQ_EVENTS, wfq_event_key(sub_id, tx_id), record).await
}

pub(crate) async fn is_wfq_consumed<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    now_ms: i64,
) -> Result<bool, HostError> {
    let marker: Option<ConsumedMarker> =
        get_kv(host, NS_WFQ_CONSUMED, &wfq_consumed_key(sub_id, tx_id)).await?;
    Ok(marker.is_some_and(|m| m.expires_at_ms > now_ms))
}

pub(crate) async fn mark_wfq_consumed<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    tx_id: &str,
    expires_at_ms: i64,
) -> Result<(), HostError> {
    let marker = ConsumedMarker { expires_at_ms };
    put_kv(host, NS_WFQ_CONSUMED, wfq_consumed_key(sub_id, tx_id), &marker).await
}

pub(crate) async fn prune_expired_wfq_events<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) {
    let prefix = format!("wfq/{sub_id}/");
    let Ok(entries) = list_kv(host, NS_WFQ_EVENTS, &prefix).await else {
        return;
    };
    for entry in entries {
        if let Ok(rec) = decode::<WfqEventRecord>(entry.value)
            && rec.expires_at_ms <= now_ms
        {
            let _ = delete_kv(host, NS_WFQ_EVENTS, entry.key).await;
        }
    }
}

async fn prune_expired_wfq_consumed<H: Host + ?Sized>(host: &H, sub_id: &str, now_ms: i64) {
    let prefix = format!("consumed/{sub_id}/");
    let Ok(entries) = list_kv(host, NS_WFQ_CONSUMED, &prefix).await else {
        return;
    };
    for entry in entries {
        if let Ok(m) = decode::<ConsumedMarker>(entry.value)
            && m.expires_at_ms <= now_ms
        {
            let _ = delete_kv(host, NS_WFQ_CONSUMED, entry.key).await;
        }
    }
}

pub(crate) async fn ingest_wfq_events<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) -> Result<Option<i64>, HostError> {
    prune_expired_wfq_consumed(host, sub_id, now_ms).await;
    let prefix = format!("wfq/{sub_id}/");
    let entries = list_kv(host, NS_WFQ_EVENTS, &prefix).await?;
    let mut last_row_id = None;
    for entry in entries {
        let Some(tx_id) = entry.key.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(rec) = decode::<WfqEventRecord>(entry.value) else {
            continue;
        };
        if rec.expires_at_ms <= now_ms || is_wfq_consumed(host, sub_id, tx_id, now_ms).await? {
            continue;
        }
        let consumed_expires = rec.expires_at_ms.saturating_add(CONSUMED_EXTRA_TTL_MS);
        mark_wfq_consumed(host, sub_id, tx_id, consumed_expires).await?;
        let row_id = update_service_queue(host, sub_id, |q| {
            q.next_row_id = q.next_row_id.saturating_add(1);
            let id = q.next_row_id;
            let row = ServiceEventRow {
                row_id: id,
                key: rec.key.clone(),
                event: rec.event.clone(),
                attempts: 0,
                lease: dyna_workflows_core::Lease::default(),
                created_at_ms: rec.created_at_ms,
            };
            let _ = dyna_workflows_core::enqueue_service_event(&mut q.rows, row, rec.latest);
            id
        })
        .await?;
        last_row_id = Some(row_id);
    }
    Ok(last_row_id)
}
