use std::collections::BTreeMap;

use dyna_session_contracts::{
    DeliverReq, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES, SESSION_INBOX,
    SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, RESP_SERVICE, SERVICE, TICK_TIMER_ID, TOPIC_TICK};
use crate::models::{CheckinsConfig, ListHoldsRes, StatusReq, StatusRes, TickReq, TickRes};
use crate::plan::{self, EscalationTarget, SessionSnapshot};
use crate::store;

pub(crate) struct CallMeta<'a> {
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    match meta.method {
        "tick" => {
            let req: TickReq = if input.is_null() {
                TickReq::default()
            } else {
                decode(input)?
            };
            encode(&run_tick(cfg, host, req).await?)
        }
        "status" => {
            let req: StatusReq = decode(input)?;
            let state = store::get_state(host, &req.session_id).await?;
            encode(&StatusRes {
                session_id: req.session_id,
                state,
            })
        }
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

pub(crate) async fn run_tick<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    req: TickReq,
) -> Result<TickRes, HostError> {
    let list_req = ListNodesReq {
        scope_id: req.room_id.filter(|s| !s.trim().is_empty()),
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
            return Ok(TickRes {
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
        let Some((c, e)) = tick_scope(cfg, host, scope_nodes).await? else {
            return Ok(TickRes {
                checkins_sent,
                escalations_sent,
            });
        };
        checkins_sent = checkins_sent.saturating_add(c);
        escalations_sent = escalations_sent.saturating_add(e);
    }
    Ok(TickRes {
        checkins_sent,
        escalations_sent,
    })
}

async fn tick_scope<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    nodes: Vec<SessionTreeNode>,
) -> Result<Option<(u32, u32)>, HostError> {
    let Some(snapshots) = build_snapshots(host, nodes).await? else {
        return Ok(None);
    };
    let plan = plan::plan_room(&snapshots, host.now_ms(), cfg);
    store::save_states(host, &plan.state_updates).await?;
    let mut checkins = 0u32;
    for notice in &plan.checkins {
        deliver_notice(host, &notice.session_id, &notice.text, true).await?;
        checkins = checkins.saturating_add(1);
    }
    let mut escalations = 0u32;
    for esc in &plan.escalations {
        match &esc.target {
            EscalationTarget::Parent(pid) => {
                deliver_notice(host, pid, &esc.text, true).await?;
            }
            EscalationTarget::OwnerFeed => {
                for sid in &esc.sessions {
                    deliver_notice(host, sid, &esc.text, false).await?;
                }
            }
        }
        escalations = escalations.saturating_add(1);
    }
    Ok(Some((checkins, escalations)))
}

async fn build_snapshots<H: Host + ?Sized>(
    host: &H,
    nodes: Vec<SessionTreeNode>,
) -> Result<Option<Vec<SessionSnapshot>>, HostError> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        let (holds_count, latest_progress_ms) = match call_json::<_, _, ListHoldsRes>(
            host,
            RESP_SERVICE,
            "list",
            &json!({ "session_id": &node.session_id }),
        )
        .await
        {
            Ok(res) => {
                let latest = res.holds.iter().map(|h| h.last_progress_at_ms).max();
                (res.holds.len(), latest)
            }
            Err(err) if is_service_not_found(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        let busy = is_session_busy(host, &node.session_id).await;
        let state = store::get_state(host, &node.session_id).await?;
        out.push(SessionSnapshot {
            id: node.session_id.clone(),
            name: node.session_id,
            parent: node.parent_id,
            open: true,
            busy,
            holds_count,
            latest_progress_ms,
            state,
        });
    }
    Ok(Some(out))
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
) -> Result<(), HostError> {
    let req = DeliverReq {
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        kind: "checkin".to_owned(),
        wake,
        immediate: false,
        dedupe_key: None,
        attachments: Vec::new(),
    };
    match host.call(SESSION_INBOX, METHOD_DELIVER, encode(&req)?).await {
        Ok(_) => Ok(()),
        Err(err) if is_service_not_found(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(cfg: &CheckinsConfig, host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(TICK_TIMER_ID.to_owned()),
        delay_ms: cfg.tick_interval_ms,
        topic: TOPIC_TICK.to_owned(),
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
