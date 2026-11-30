use std::collections::BTreeSet;

use dyna_room::tree::{Node, Tree};
use nacho_contracts::services;
#[cfg(feature = "native")]
use nacho_contracts::timer::CancelOwnerTimersReq;
use nacho_contracts::timer::{CancelTimerReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::domain::RoomTreeSnapshot;
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{
    ID, LINK_SERVICE, ROOMS_SERVICE, SERVICE, TIMER_ID, TOPIC_FIRED, TOPIC_TICK,
};
use crate::models::{ListSessionsRes, RoomMetaRes};

pub(crate) fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}

pub(crate) async fn register_link_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "service": SERVICE,
        "methods": ["link_subscription"]
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
}

pub(crate) async fn schedule_next_timer<H: Host + ?Sized>(host: &H, delay_ms: u64) {
    let req = ScheduleTimerReq {
        timer_id: Some(TIMER_ID.to_owned()),
        delay_ms,
        topic: TOPIC_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = host
        .call(services::TIMER, "schedule", encode(&req).unwrap_or(Value::Null))
        .await;
}

pub(crate) async fn cancel_next_timer<H: Host + ?Sized>(host: &H) {
    let req = CancelTimerReq {
        timer_id: TIMER_ID.to_owned(),
    };
    let _ = host
        .call(services::TIMER, "cancel", encode(&req).unwrap_or(Value::Null))
        .await;
}

#[cfg(feature = "native")]
pub(crate) async fn cancel_owner_timers<H: Host + ?Sized>(host: &H) {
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

pub(crate) async fn is_room_paused<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<bool, HostError> {
    if room_id.is_empty() {
        return Ok(false);
    }
    let req = json!({ "room_id": room_id });
    match call_json::<_, _, RoomMetaRes>(host, ROOMS_SERVICE, "get_room", &req).await {
        Ok(meta) => Ok(meta.paused),
        Err(err) if is_service_not_found(&err) => Ok(false),
        Err(err) => Err(err),
    }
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
    for entry in res.sessions {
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
    }))
}

pub(crate) async fn post_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
) {
    if room_id.is_empty() {
        return;
    }
    let req = json!({
        "room_id": room_id,
        "target_session_id": target_session_id,
        "text": text
    });
    let _ = host.call(ROOMS_SERVICE, "post_notice", req).await;
}

pub(crate) async fn emit_fired<H: Host + ?Sized>(host: &H, payload: Value) {
    let _ = host.emit(TOPIC_FIRED, payload).await;
}
