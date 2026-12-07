use std::collections::{BTreeMap, BTreeSet};

use dyna_room::tree::{Node, Tree};
use dyna_session_contracts::{
    DeliverReq, JobCompletion, JobWait, JobWaitTransition, ListNodesReq, ListNodesRes,
    METHOD_DELIVER, METHOD_LIST_NODES, SESSION_INBOX, SESSION_TREE, TOPIC_JOB_WAIT,
};
use nacho_contracts::services;
#[cfg(feature = "native")]
use nacho_contracts::timer::CancelOwnerTimersReq;
use nacho_contracts::timer::ScheduleTimerReq;
use serde_json::{Value, json};

use crate::domain::RoomTreeSnapshot;
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{ID, RESP_SERVICE, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_TICK};

pub(crate) fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(TICK_TIMER_ID.to_owned()),
        delay_ms: TICK_INTERVAL_MS,
        topic: TOPIC_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = host
        .call(services::TIMER, "schedule", encode(&req).unwrap_or(Value::Null))
        .await;
}

#[cfg(feature = "native")]
pub(crate) async fn cancel_tick<H: Host + ?Sized>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = host
        .call(
            services::TIMER,
            "cancel_owner",
            encode(&req).unwrap_or(Value::Null),
        )
        .await;
}

pub(crate) async fn load_room_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<RoomTreeSnapshot>, HostError> {
    if room_id.is_empty() {
        return Ok(None);
    }
    let req = ListNodesReq {
        scope_id: Some(room_id.to_owned()),
        include_inactive: true,
    };
    let res = match call_json::<_, _, ListNodesRes>(host, SESSION_TREE, METHOD_LIST_NODES, &req)
        .await
    {
        Ok(r) => r,
        Err(err) if is_service_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut nodes = Vec::with_capacity(res.nodes.len());
    let mut inactive = BTreeSet::new();
    let mut names = BTreeMap::new();
    for entry in res.nodes {
        if let Some(name) = entry.name {
            names.insert(entry.session_id.clone(), name);
        }
        if !entry.active {
            inactive.insert(entry.session_id.clone());
        }
        nodes.push(Node {
            id: entry.session_id,
            parent: entry.parent_id,
            host: String::new(),
        });
    }
    Ok(Some(RoomTreeSnapshot {
        tree: Tree::new(nodes),
        inactive,
        names,
    }))
}

pub(crate) async fn post_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
) {
    post_notice_with_timing(host, room_id, target_session_id, text, false).await;
}

pub(crate) async fn post_immediate_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
) {
    post_notice_with_timing(host, room_id, target_session_id, text, true).await;
}

async fn post_notice_with_timing<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
    immediate: bool,
) {
    if room_id.is_empty() {
        return;
    }
    let req = DeliverReq {
        session_id: target_session_id.unwrap_or_default().to_owned(),
        scope_id: target_session_id.is_none().then(|| room_id.to_owned()),
        text: text.to_owned(),
        kind: "ops".to_owned(),
        wake: target_session_id.is_some(),
        immediate,
        ..DeliverReq::default()
    };
    if let Ok(payload) = encode(&req) {
        let _ = host.call(SESSION_INBOX, METHOD_DELIVER, payload).await;
    }
}

pub(crate) async fn emit_job_wait<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    id: &str,
    label: &str,
) -> Result<(), HostError> {
    let event = JobWait {
        session_id: session_id.to_owned(),
        id: id.to_owned(),
        label: label.to_owned(),
        transition: JobWaitTransition::Background,
        waiting: false,
    };
    match host.emit_intercept(TOPIC_JOB_WAIT, encode(&event)?).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn post_job_completion_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: &str,
    text: &str,
    completion: (JobCompletion, String),
) {
    if room_id.is_empty() || target_session_id.is_empty() {
        return;
    }
    let (job_completion, dedupe_key) = completion;
    let req = DeliverReq {
        session_id: target_session_id.to_owned(),
        scope_id: None,
        text: text.to_owned(),
        kind: "ops".to_owned(),
        wake: true,
        immediate: true,
        dedupe_key: Some(dedupe_key),
        job_completion: Some(job_completion),
        ..DeliverReq::default()
    };
    if let Ok(payload) = encode(&req) {
        let _ = host.call(SESSION_INBOX, METHOD_DELIVER, payload).await;
    }
}

pub(crate) async fn list_active_session_ids<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<String>, HostError> {
    let req = ListNodesReq {
        scope_id: None,
        include_inactive: false,
    };
    let res = match call_json::<_, _, ListNodesRes>(host, SESSION_TREE, METHOD_LIST_NODES, &req)
        .await
    {
        Ok(r) => r,
        Err(err) if is_service_not_found(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(res
        .nodes
        .into_iter()
        .filter(|n| n.active)
        .map(|n| n.session_id)
        .collect())
}

pub(crate) async fn list_job_hold_ids<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Vec<String>, HostError> {
    let req = json!({
        "session_id": session_id,
        "kind": "job"
    });
    let res = match host.call(RESP_SERVICE, "list", req).await {
        Ok(val) => val,
        Err(err) if is_service_not_found(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(res["holds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|h| h["kind"].as_str() == Some("job"))
        .filter_map(|h| h["id"].as_str().map(str::to_owned))
        .collect())
}

pub(crate) async fn resp_release_job<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    job_id: &str,
) {
    let req = json!({
        "session_id": session_id,
        "kind": "job",
        "id": job_id
    });
    let _ = host.call(RESP_SERVICE, "release", req).await;
}

pub(crate) async fn resp_hold_question<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_id: &str,
    question_id: &str,
    label: &str,
) -> Result<(), HostError> {
    let req = json!({
        "plugin_id": ID,
        "session_id": session_id,
        "kind": "question",
        "id": question_id,
        "label": label,
        "metadata": { "room_id": room_id, "question_id": question_id }
    });
    match host.call(RESP_SERVICE, "hold", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn resp_release_question<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    question_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "session_id": session_id,
        "kind": "question",
        "id": question_id
    });
    match host.call(RESP_SERVICE, "release", req).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn emit_event<H: Host + ?Sized>(host: &H, topic: &str, data: Value) {
    let _ = host.emit(topic, data).await;
}
