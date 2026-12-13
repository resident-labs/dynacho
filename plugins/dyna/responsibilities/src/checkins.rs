use std::collections::BTreeMap;

use dyna_session_contracts::{
    DeliverReq, DeliverRes, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::checkins_plan::{self, EscalationNotice, EscalationTarget, SessionSnapshot};
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{CHECKINS_TICK_TIMER_ID, ID, TOPIC_CHECKINS_TICK};
use crate::models::{
    CheckinStatusReq, CheckinStatusRes, CheckinTickReq, CheckinTickRes, CheckinsConfig,
};
use crate::store;

pub(crate) async fn status<H: Host + ?Sized>(
    host: &H,
    req: CheckinStatusReq,
) -> Result<CheckinStatusRes, HostError> {
    let state = store::get_checkin_state(host, &req.session_id).await?;
    Ok(CheckinStatusRes {
        session_id: req.session_id,
        state,
    })
}

pub(crate) async fn run_tick<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    req: CheckinTickReq,
) -> Result<CheckinTickRes, HostError> {
    let list_req = ListNodesReq {
        scope_id: req.room_id.filter(|s| !s.trim().is_empty()),
        ..ListNodesReq::default()
    };
    let nodes = match call_json::<_, _, ListNodesRes>(
        host,
        SESSION_TREE,
        METHOD_LIST_NODES,
        &list_req,
    )
    .await
    {
        Ok(res) => res.nodes,
        Err(err) if is_service_not_found(&err) => {
            return Ok(CheckinTickRes {
                checkins_sent: 0,
                escalations_sent: 0,
            });
        }
        Err(err) => return Err(err),
    };
    let mut by_scope: BTreeMap<String, Vec<SessionTreeNode>> = BTreeMap::new();
    for node in nodes {
        by_scope.entry(node.scope_id.clone()).or_default().push(node);
    }
    let mut checkins_sent = 0u32;
    let mut escalations_sent = 0u32;
    for scope_nodes in by_scope.into_values() {
        let (c, e) = tick_scope(cfg, host, scope_nodes).await?;
        checkins_sent = checkins_sent.saturating_add(c);
        escalations_sent = escalations_sent.saturating_add(e);
    }
    Ok(CheckinTickRes {
        checkins_sent,
        escalations_sent,
    })
}

async fn tick_scope<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    nodes: Vec<SessionTreeNode>,
) -> Result<(u32, u32), HostError> {
    let snapshots = build_snapshots(host, nodes).await?;
    let plan = checkins_plan::plan_room(&snapshots, host.now_ms(), cfg);
    for (sid, state) in &plan.state_updates {
        store::save_checkin_state(host, sid, state).await?;
    }
    let mut checkins = 0u32;
    for notice in &plan.checkins {
        deliver_notice(host, &notice.session_id, &notice.text, true).await?;
        checkins = checkins.saturating_add(1);
    }
    let mut escalations = 0u32;
    for esc in &plan.escalations {
        if deliver_escalation(host, esc).await? {
            escalations = escalations.saturating_add(1);
        }
    }
    Ok((checkins, escalations))
}

async fn deliver_escalation<H: Host + ?Sized>(
    host: &H,
    esc: &EscalationNotice,
) -> Result<bool, HostError> {
    match &esc.target {
        EscalationTarget::Parent(pid) => {
            if !deliver_notice(host, pid, &esc.text, true).await? {
                return Ok(false);
            }
            for (sid, state) in &esc.sessions {
                store::save_checkin_state(host, sid, state).await?;
            }
            Ok(true)
        }
        EscalationTarget::OwnerFeed => {
            let mut delivered = false;
            for (sid, state) in &esc.sessions {
                if deliver_notice(host, sid, &esc.text, false).await? {
                    store::save_checkin_state(host, sid, state).await?;
                    delivered = true;
                }
            }
            Ok(delivered)
        }
    }
}

async fn build_snapshots<H: Host + ?Sized>(
    host: &H,
    nodes: Vec<SessionTreeNode>,
) -> Result<Vec<SessionSnapshot>, HostError> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        let holds = store::list_session_holds(host, &node.session_id).await?;
        let latest_progress_ms = holds.iter().map(|h| h.last_progress_at_ms).max();
        let busy = is_session_busy(host, &node.session_id).await;
        let state = store::get_checkin_state(host, &node.session_id).await?;
        out.push(SessionSnapshot {
            id: node.session_id.clone(),
            name: node.session_id,
            parent: node.parent_id,
            open: true,
            busy,
            holds_count: holds.len(),
            latest_progress_ms,
            state,
        });
    }
    Ok(out)
}

async fn is_session_busy<H: Host + ?Sized>(host: &H, session_id: &str) -> bool {
    match host
        .call(
            services::RUNTIMES,
            "turn_status",
            json!({ "session_id": session_id }),
        )
        .await
    {
        Ok(val) => val.get("running").and_then(Value::as_bool).unwrap_or(false),
        Err(_) => false,
    }
}

async fn deliver_notice<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
    wake: bool,
) -> Result<bool, HostError> {
    let req = DeliverReq {
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        kind: "checkin".to_owned(),
        wake,
        ..DeliverReq::default()
    };
    match call_json::<_, _, DeliverRes>(host, SESSION_INBOX, METHOD_DELIVER, &req).await {
        Ok(res) => Ok(res.delivered),
        Err(err) if is_service_not_found(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(cfg: &CheckinsConfig, host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(CHECKINS_TICK_TIMER_ID.to_owned()),
        delay_ms: cfg.tick_interval_ms,
        topic: TOPIC_CHECKINS_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = host
        .call(services::TIMER, "schedule", encode(&req).unwrap_or(Value::Null))
        .await;
}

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

fn is_service_not_found(err: &HostError) -> bool {
    err.code == "service_not_found"
}
