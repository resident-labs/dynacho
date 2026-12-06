use std::collections::BTreeMap;

use dyna_session_contracts::{
    DeliverReq, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES, SESSION_INBOX,
    SESSION_TREE,
};
use nacho_contracts::services;
#[cfg(feature = "native")]
use nacho_contracts::timer::CancelOwnerTimersReq;
use nacho_contracts::timer::{CancelTimerReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::domain::TreeSnapshot;
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{
    GITHUB_POLL_TIMER_ID, ID, TIMER_ID, TOPIC_FIRED, TOPIC_GITHUB_POLL, TOPIC_TICK,
};
use crate::models::SubscriptionRecord;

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

pub(crate) async fn try_schedule_github_poll_timer<H: Host + ?Sized>(
    host: &H,
    delay_ms: u64,
) -> Result<(), HostError> {
    let req = ScheduleTimerReq {
        timer_id: Some(GITHUB_POLL_TIMER_ID.to_owned()),
        delay_ms,
        topic: TOPIC_GITHUB_POLL.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    host.call(services::TIMER, "schedule", encode(&req)?).await?;
    Ok(())
}

pub(crate) async fn cancel_github_poll_timer<H: Host + ?Sized>(host: &H) {
    let req = CancelTimerReq {
        timer_id: GITHUB_POLL_TIMER_ID.to_owned(),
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

pub(crate) async fn load_tree<H: Host + ?Sized>(
    host: &H,
    scope_id: &str,
) -> Result<TreeSnapshot, HostError> {
    let req = ListNodesReq {
        scope_id: (!scope_id.is_empty()).then(|| scope_id.to_owned()),
        ..ListNodesReq::default()
    };
    let res: ListNodesRes = call_json(host, SESSION_TREE, METHOD_LIST_NODES, &req).await?;
    let mut nodes = BTreeMap::new();
    for node in res.nodes {
        nodes.insert(node.session_id.clone(), node);
    }
    Ok(TreeSnapshot { nodes })
}

pub(crate) async fn deliver_notice<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
    immediate: bool,
) {
    let _ = try_deliver_notice(host, session_id, text, immediate, None).await;
}

pub(crate) async fn try_deliver_notice<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
    immediate: bool,
    dedupe_key: Option<String>,
) -> Result<(), HostError> {
    if session_id.trim().is_empty() {
        return Ok(());
    }
    let req = DeliverReq {
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        kind: "subscription".to_owned(),
        wake: true,
        immediate,
        dedupe_key,
        ..DeliverReq::default()
    };
    let payload = encode(&req)?;
    host.call(SESSION_INBOX, METHOD_DELIVER, payload).await?;
    Ok(())
}

pub(crate) async fn emit_fired<H: Host + ?Sized>(host: &H, payload: Value) {
    let _ = host.emit(TOPIC_FIRED, payload).await;
}

pub(crate) async fn call_deliver_event<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    room_id: &str,
    event: Value,
) {
    let _ = try_call_deliver_event(host, sub, room_id, event).await;
}

pub(crate) async fn try_call_deliver_event<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    room_id: &str,
    event: Value,
) -> Result<(), HostError> {
    let Some(svc) = sub.deliver_service.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let req = json!({
        "subscription_id": sub.id,
        "room_id": room_id,
        "key": sub.key,
        "event": event,
        "latest": sub.latest,
        "deliver_owner": sub.deliver_owner,
    });
    host.call(svc, "on_subscription_event", req).await?;
    Ok(())
}

pub(crate) async fn call_deliver_lifecycle<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    action: &str,
) {
    let Some(svc) = sub.deliver_service.as_deref().filter(|s| !s.is_empty()) else {
        return;
    };
    let enabled = action != "remove" && sub.is_enabled();
    let req = json!({
        "subscription_id": sub.id,
        "room_id": sub.room_id,
        "action": action,
        "enabled": enabled,
        "deliver_owner": sub.deliver_owner,
    });
    let _ = host.call(svc, "on_subscription_lifecycle", req).await;
}
