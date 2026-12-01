use std::collections::{BTreeMap, BTreeSet};

use dyna_room::tree::{Node, Tree};
use nacho_contracts::services;
#[cfg(feature = "native")]
use nacho_contracts::timer::CancelOwnerTimersReq;
use nacho_contracts::timer::ScheduleTimerReq;
use serde_json::{Value, json};

use crate::domain::RoomTreeSnapshot;
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{
    ID, LINK_SERVICE, RESP_SERVICE, ROOMS_SERVICE, SERVICE, TICK_INTERVAL_MS, TICK_TIMER_ID,
    TOPIC_TICK,
};
use crate::models::{ExecuteApprovedReq, ListSessionsRes};

pub(crate) fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) async fn register_link_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "plugin_id": ID,
        "service": SERVICE,
        "methods": ["link_op", "link_question", "link_tool", "link_tool_defs"]
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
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
    let req = json!({ "room_id": room_id });
    let res = match call_json::<_, _, ListSessionsRes>(host, ROOMS_SERVICE, "list_sessions", &req)
        .await
    {
        Ok(r) => r,
        Err(err) if is_service_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut nodes = Vec::with_capacity(res.sessions.len());
    let mut inactive = BTreeSet::new();
    let mut names = BTreeMap::new();
    for entry in res.sessions {
        names.insert(entry.session.id.clone(), entry.session.name.clone());
        if entry.session.state != "open" {
            inactive.insert(entry.session.id.clone());
        }
        nodes.push(Node {
            id: entry.session.id,
            parent: entry.session.parent,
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
    let req = json!({
        "room_id": room_id,
        "target_session_id": target_session_id,
        "text": text,
        "immediate": immediate
    });
    let _ = host.call(ROOMS_SERVICE, "post_notice", req).await;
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

pub(crate) async fn invoke_execute_approved<H: Host + ?Sized>(
    host: &H,
    execute_service: &str,
    req: &ExecuteApprovedReq,
) -> Result<Value, HostError> {
    host.call(execute_service, "execute_approved", encode(req)?).await
}

pub(crate) async fn emit_event<H: Host + ?Sized>(host: &H, topic: &str, data: Value) {
    let _ = host.emit(topic, data).await;
}
