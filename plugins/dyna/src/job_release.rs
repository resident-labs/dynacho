use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde_json::Value;

use crate::api::RoomsState;
use crate::fold::{Session, load_session};
use crate::host::{Host, HostError, call_json};
use crate::models::SessionRuntime;
use crate::quota_wait::work_namespace;
use crate::{resp, store};

const PENDING_PREFIX: &str = "release_pending/";

pub(crate) fn pending_key(session_id: &str, job_id: &str) -> String {
    format!("{PENDING_PREFIX}{session_id}/{job_id}")
}

fn parse_key(key: &str) -> Option<(&str, &str)> {
    let (session_id, job_id) = key.strip_prefix(PENDING_PREFIX)?.split_once('/')?;
    (!session_id.is_empty() && !job_id.is_empty()).then_some((session_id, job_id))
}

pub(crate) async fn release_claimed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session: &mut Session,
    jobs: &[String],
) {
    let namespace = work_namespace(room_id);
    let session_id = session.id().to_owned();
    let mut released = Vec::new();
    for job_id in jobs {
        let indexed = put_pending(host, &namespace, &session_id, job_id)
            .await
            .is_ok();
        if resp::release_job_confirmed(host, &session_id, job_id)
            .await
            .is_ok()
        {
            released.push(job_id.clone());
        } else if !indexed {
            let _ = put_pending(host, &namespace, &session_id, job_id).await;
        }
    }
    if released.is_empty() {
        return;
    }
    session
        .value
        .pending_job_releases
        .retain(|job| !released.contains(job));
    if session.save(host).await.is_err() {
        return;
    }
    for job_id in &released {
        let _ = store::del_kv(host, &namespace, &pending_key(&session_id, job_id)).await;
    }
}

pub(crate) async fn heal_index<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    rt: &SessionRuntime,
) -> Result<(), HostError> {
    let namespace = work_namespace(room_id);
    for job_id in &rt.pending_job_releases {
        let key = pending_key(session_id, job_id);
        if store::get_kv::<H, Value>(host, &namespace, &key)
            .await?
            .is_none()
        {
            put_pending(host, &namespace, session_id, job_id).await?;
        }
    }
    Ok(())
}

pub(crate) async fn retry_pending<H: Host + ?Sized>(state: &RoomsState, host: &H, room_id: &str) {
    let namespace = work_namespace(room_id);
    let req = KvListReq {
        namespace: namespace.clone(),
        prefix: PENDING_PREFIX.to_owned(),
    };
    let Ok(res) = call_json::<_, _, KvListRes>(host, services::STORAGE, "kv_list", &req).await
    else {
        return;
    };
    for entry in res.entries {
        let _ = retry(state, host, (room_id, &namespace), &entry.key).await;
    }
}

async fn retry<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, namespace): (&str, &str),
    key: &str,
) -> Result<(), HostError> {
    let Some((session_id, job_id)) = parse_key(key) else {
        return Ok(());
    };
    let mut session = load_session(state, host, room_id, session_id).await?;
    if session
        .value
        .pending_job_releases
        .iter()
        .any(|job| job == job_id)
    {
        resp::release_job_confirmed(host, session_id, job_id).await?;
        session
            .value
            .pending_job_releases
            .retain(|job| job != job_id);
        session.save(host).await?;
    }
    store::del_kv(host, namespace, key).await
}

async fn put_pending<H: Host + ?Sized>(
    host: &H,
    namespace: &str,
    session_id: &str,
    job_id: &str,
) -> Result<(), HostError> {
    store::put_kv(host, namespace, &pending_key(session_id, job_id), &true).await
}
