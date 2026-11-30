use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use dyna_caller::CallerPolicy;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{ID, RESP_SERVICE, ROOMS_SERVICE, SERVICE, TICK_TIMER_ID, TOPIC_TICK};
use crate::models::{
    CheckinsConfig, ListHoldsRes, ListRoomsRes, ListSessionsRes, StatusReq, StatusRes, TickReq,
    TickRes,
};
use crate::plan::{self, EscalationTarget, SessionSnapshot};
use crate::store;

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow("tick", &["dyna.rooms", "dyna.owner", "dyna.checkins"])
        .allow_any("status")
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
            caller_policy()
                .check(meta.caller, "tick")
                .map_err(|err| HostError::new("forbidden", err.to_string()))?;
            let req: TickReq = if input.is_null() {
                TickReq::default()
            } else {
                decode(input)?
            };
            encode(&run_tick(cfg, host, req).await?)
        }
        "status" => {
            caller_policy()
                .check(meta.caller, "status")
                .map_err(|err| HostError::new("forbidden", err.to_string()))?;
            let req: StatusReq = decode(input)?;
            let (state, _) = store::get_state(host, &req.session_id).await?;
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
    let rooms = match call_json::<_, _, ListRoomsRes>(host, ROOMS_SERVICE, "list_rooms", &json!({}))
        .await
    {
        Ok(res) => res.rooms,
        Err(err) if is_service_not_found(&err) => {
            return Ok(TickRes {
                checkins_sent: 0,
                escalations_sent: 0,
            });
        }
        Err(err) => return Err(err),
    };
    let mut checkins_sent = 0u32;
    let mut escalations_sent = 0u32;
    for room in rooms {
        if room.paused {
            continue;
        }
        if req.room_id.as_deref().is_some_and(|filter| filter != room.id) {
            continue;
        }
        let Some((c, e)) = tick_room(cfg, host, &room.id).await? else {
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

async fn tick_room<H: Host + ?Sized>(
    cfg: &CheckinsConfig,
    host: &H,
    room_id: &str,
) -> Result<Option<(u32, u32)>, HostError> {
    let sessions = match call_json::<_, _, ListSessionsRes>(
        host,
        ROOMS_SERVICE,
        "list_sessions",
        &json!({ "room_id": room_id }),
    )
    .await
    {
        Ok(res) => res.sessions,
        Err(err) if is_service_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(snapshots) = build_snapshots(host, sessions).await? else {
        return Ok(None);
    };
    let plan = plan::plan_room(&snapshots, host.now_ms(), cfg);
    store::save_states_cas(host, &plan.state_updates).await?;
    let mut checkins = 0u32;
    for notice in &plan.checkins {
        post_notice(host, room_id, Some(&notice.session_id), &notice.text).await?;
        checkins = checkins.saturating_add(1);
    }
    let mut escalations = 0u32;
    for esc in &plan.escalations {
        let target = match &esc.target {
            EscalationTarget::Parent(pid) => Some(pid.as_str()),
            EscalationTarget::OwnerFeed => None,
        };
        post_notice(host, room_id, target, &esc.text).await?;
        escalations = escalations.saturating_add(1);
    }
    Ok(Some((checkins, escalations)))
}

async fn build_snapshots<H: Host + ?Sized>(
    host: &H,
    sessions: Vec<crate::models::RoomSessionSummary>,
) -> Result<Option<Vec<SessionSnapshot>>, HostError> {
    let mut out = Vec::with_capacity(sessions.len());
    for summary in sessions {
        let open = summary.session.state != "closed";
        let (holds_count, latest_progress_ms) = if open {
            match call_json::<_, _, ListHoldsRes>(
                host,
                RESP_SERVICE,
                "list",
                &json!({ "session_id": &summary.session.id }),
            )
            .await
            {
                Ok(res) => {
                    let latest = res.holds.iter().map(|h| h.last_progress_at_ms).max();
                    (res.holds.len(), latest)
                }
                Err(err) if is_service_not_found(&err) => return Ok(None),
                Err(err) => return Err(err),
            }
        } else {
            (0, None)
        };
        let (state, _) = store::get_state(host, &summary.session.id).await?;
        out.push(SessionSnapshot {
            id: summary.session.id,
            name: summary.session.name,
            parent: summary.session.parent,
            open,
            busy: summary.busy,
            holds_count,
            latest_progress_ms,
            state,
        });
    }
    Ok(Some(out))
}

async fn post_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
) -> Result<(), HostError> {
    let req = json!({
        "room_id": room_id,
        "target_session_id": target_session_id,
        "text": text
    });
    match host.call(ROOMS_SERVICE, "post_notice", req).await {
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
