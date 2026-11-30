use dyna_caller::CallerPolicy;
use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::domain::{
    HoldAction, OpCtx, TransferAction, apply_done, apply_item, apply_set,
    apply_transfer_goal, ended_goal_error, filter_and_sort_list, recent_journal,
    resolve_goal_index, validate_client_id, validate_non_empty,
};
use crate::host::{Gate, Host, HostError, decode, encode};
use crate::integrations::{
    load_room_tree, register_link_allowlist, resp_hold, resp_holder, resp_progress, resp_release,
};
use crate::manifest::{SERVICE, TOPIC_LINK_READY, TOPIC_TRANSFERRED};
use crate::models::{
    DoneGoalReq, GOAL_DETAIL_LIMIT, GoalJournalEntry, GoalOrigin, GoalState, ItemGoalReq,
    ItemGoalRes, JournalGoalReq, JournalGoalRes, LinkEnvelope, ListGoalsReq, ListGoalsRes,
    SetGoalReq, SetGoalRes, TransferredEvent, TransferredHold,
};
use crate::store::{get_journal, get_room_goals, list_room_goals, put_journal, put_room_goals};

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &["set", "item", "done", "journal"],
            &["dyna.owner", "dyna.rooms", "dyna.goals"],
        )
        .allow_any("list")
        .allow("link_goal", &["dyna.link"])
}

fn actor_principal(actor_session: Option<&str>) -> Principal {
    match actor_session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sid) => Principal::session(sid),
        None => Principal::Owner,
    }
}

fn require_room_id(room_id: &str) -> Result<(), HostError> {
    if room_id.trim().is_empty() {
        return Err(HostError::new("invalid_input", "room_id is required"));
    }
    Ok(())
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    caller_policy()
        .check(meta.caller, meta.method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match meta.method {
        "set" => encode(&handle_set(host, gate, decode(input)?).await?),
        "item" => encode(&handle_item(host, gate, decode(input)?).await?),
        "done" => {
            handle_done(host, gate, decode(input)?).await?;
            Ok(json!({}))
        }
        "journal" => encode(&handle_journal(host, gate, decode(input)?).await?),
        "list" => encode(&handle_list(host, decode(input)?).await?),
        "link_goal" => handle_link_goal(host, gate, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

async fn handle_link_goal<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    env: LinkEnvelope,
) -> Result<Value, HostError> {
    let mut obj = match env.payload {
        Value::Object(map) => map,
        _ => {
            return Err(HostError::new(
                "invalid_input",
                "link_goal payload must be a JSON object",
            ));
        }
    };
    let action = obj
        .remove("action")
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| HostError::new("invalid_input", "action is required"))?;
    obj.insert("room_id".to_owned(), Value::String(env.room_id));
    obj.insert("actor_session".to_owned(), Value::String(env.session_id));
    let stamped = Value::Object(obj);
    match action.as_str() {
        "set" => encode(&handle_set(host, gate, decode(stamped)?).await?),
        "item" => encode(&handle_item(host, gate, decode(stamped)?).await?),
        "done" => {
            handle_done(host, gate, decode(stamped)?).await?;
            Ok(json!({}))
        }
        "journal" => encode(&handle_journal(host, gate, decode(stamped)?).await?),
        "list" => encode(&handle_list(host, decode(stamped)?).await?),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported goal action '{other}'"),
        )),
    }
}

async fn handle_set<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: SetGoalReq,
) -> Result<SetGoalRes, HostError> {
    require_room_id(&req.room_id)?;
    let client_id = validate_client_id(req.client_id.as_deref())?;
    let actor = actor_principal(req.actor_session.as_deref());
    let is_create = req.goal.as_deref().is_none_or(|s| s.trim().is_empty());
    let origin = client_id.filter(|_| is_create).map(|client_id| GoalOrigin {
        caller: actor.session_id().unwrap_or("owner").to_owned(),
        client_id,
    });
    let tree = load_room_tree(host, &req.room_id).await?;
    let (goal, hold_action) = {
        let _hold = gate.hold().await;
        let mut room = get_room_goals(host, &req.room_id).await?;
        let hit = origin
            .as_ref()
            .and_then(|o| room.goals.iter().find(|g| g.origin.as_ref() == Some(o)))
            .cloned();
        if let Some(existing) = hit {
            let heal = match existing.session.as_deref() {
                Some(session) if existing.state == GoalState::Active => HoldAction::Hold {
                    session: session.to_owned(),
                    goal_id: existing.id.clone(),
                    label: existing.text.clone(),
                },
                _ => HoldAction::None,
            };
            (existing, heal)
        } else {
            let ctx = OpCtx {
                tree: tree.as_ref(),
                actor: &actor,
                now_ms: host.now_ms(),
            };
            let outcome = apply_set(&mut room, &req, &ctx, origin)?;
            put_room_goals(host, &req.room_id, &room).await?;
            (outcome.goal, outcome.hold_action)
        }
    };
    apply_hold_action(host, &req.room_id, hold_action).await?;
    Ok(SetGoalRes { goal })
}

async fn apply_hold_action<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    action: HoldAction,
) -> Result<(), HostError> {
    match action {
        HoldAction::None => Ok(()),
        HoldAction::Hold {
            session,
            goal_id,
            label,
        } => resp_hold(host, &session, room_id, &goal_id, &label).await,
        HoldAction::Progress {
            session,
            goal_id,
            label,
        } => resp_progress(host, &session, room_id, &goal_id, Some(&label)).await,
        HoldAction::Reassign {
            old_session,
            new_session,
            goal_id,
            label,
        } => {
            resp_release(host, &old_session, room_id, &goal_id).await?;
            resp_hold(host, &new_session, room_id, &goal_id, &label).await
        }
    }
}

async fn handle_item<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: ItemGoalReq,
) -> Result<ItemGoalRes, HostError> {
    require_room_id(&req.room_id)?;
    let actor = actor_principal(req.actor_session.as_deref());
    let tree = load_room_tree(host, &req.room_id).await?;
    let (item, progress) = {
        let _hold = gate.hold().await;
        let mut room = get_room_goals(host, &req.room_id).await?;
        let ctx = OpCtx {
            tree: tree.as_ref(),
            actor: &actor,
            now_ms: host.now_ms(),
        };
        let applied = apply_item(&mut room, &req, &ctx)?;
        put_room_goals(host, &req.room_id, &room).await?;
        applied
    };
    if let Some((session, goal_id)) = progress {
        resp_progress(host, &session, &req.room_id, &goal_id, None).await?;
    }
    Ok(ItemGoalRes { item })
}

async fn handle_done<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: DoneGoalReq,
) -> Result<(), HostError> {
    require_room_id(&req.room_id)?;
    let actor = actor_principal(req.actor_session.as_deref());
    let tree = load_room_tree(host, &req.room_id).await?;
    let release = {
        let _hold = gate.hold().await;
        let mut room = get_room_goals(host, &req.room_id).await?;
        let ctx = OpCtx {
            tree: tree.as_ref(),
            actor: &actor,
            now_ms: host.now_ms(),
        };
        let release = apply_done(&mut room, &req, &ctx)?;
        put_room_goals(host, &req.room_id, &room).await?;
        release
    };
    if let Some((session, goal_id)) = release {
        resp_release(host, &session, &req.room_id, &goal_id).await?;
    }
    Ok(())
}

async fn handle_journal<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: JournalGoalReq,
) -> Result<JournalGoalRes, HostError> {
    require_room_id(&req.room_id)?;
    let actor = actor_principal(req.actor_session.as_deref());
    let write_text = req
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(raw_text) = write_text else {
        let room = get_room_goals(host, &req.room_id).await?;
        let idx = resolve_goal_index(&room.goals, req.goal.as_deref(), &actor)?;
        let journal = get_journal(host, &req.room_id, &room.goals[idx].id).await?;
        return Ok(recent_journal(&journal.entries));
    };
    let text = validate_non_empty(Some(raw_text), GOAL_DETAIL_LIMIT, "text")?;
    let tree = load_room_tree(host, &req.room_id).await?;
    let ctx = OpCtx {
        tree: tree.as_ref(),
        actor: &actor,
        now_ms: host.now_ms(),
    };
    append_journal_entry(host, gate, &req, &ctx, &text).await
}

async fn append_journal_entry<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: &JournalGoalReq,
    ctx: &OpCtx<'_>,
    text: &str,
) -> Result<JournalGoalRes, HostError> {
    let (holder, goal_id, journal) = {
        let _hold = gate.hold().await;
        let mut room = get_room_goals(host, &req.room_id).await?;
        let idx = resolve_goal_index(&room.goals, req.goal.as_deref(), ctx.actor)?;
        if room.goals[idx].state != GoalState::Active {
            return Err(ended_goal_error(&room.goals, &room.goals[idx], ctx.actor));
        }
        if let Some(t) = ctx.tree {
            t.check_tend(ctx.actor, room.goals[idx].session.as_deref())?;
        }
        let goal_id = room.goals[idx].id.clone();
        let holder = room.goals[idx].session.clone();
        let mut journal = get_journal(host, &req.room_id, &goal_id).await?;
        let now = ctx.now_ms;
        journal.entries.push(GoalJournalEntry {
            text: text.to_owned(),
            created_at_ms: now,
        });
        put_journal(host, &req.room_id, &goal_id, &journal).await?;
        room.goals[idx].updated_at_ms = now;
        put_room_goals(host, &req.room_id, &room).await?;
        (holder, goal_id, journal)
    };
    if let Some(session) = holder {
        resp_progress(host, &session, &req.room_id, &goal_id, None).await?;
    }
    Ok(recent_journal(&journal.entries))
}

async fn handle_list<H: Host + ?Sized>(
    host: &H,
    req: ListGoalsReq,
) -> Result<ListGoalsRes, HostError> {
    require_room_id(&req.room_id)?;
    let room = get_room_goals(host, &req.room_id).await?;
    let tree = load_room_tree(host, &req.room_id).await?;
    let root_id = tree.as_ref().and_then(|t| t.tree.root());
    let goals = filter_and_sort_list(&room.goals, req.session.as_deref(), root_id, req.all);
    Ok(ListGoalsRes { goals })
}

pub(crate) async fn restore_missing_holds<H: Host + ?Sized>(host: &H, gate: &Gate) {
    let Ok(rooms) = list_room_goals(host).await else {
        return;
    };
    for (room_id, room) in rooms {
        for goal in &room.goals {
            let Some(session) = goal.session.as_deref() else {
                continue;
            };
            if goal.state != GoalState::Active {
                continue;
            }
            match resp_holder(host, &room_id, &goal.id).await {
                Ok(None) => {
                    let _ = resp_hold(host, session, &room_id, &goal.id, &goal.text).await;
                }
                Ok(Some(holder)) if holder != session => {
                    let adoption = Adoption {
                        room_id: &room_id,
                        goal_id: &goal.id,
                        stale_session: session,
                        holder: &holder,
                    };
                    let _ = adopt_holder(host, gate, &adoption).await;
                }
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Adoption<'a> {
    room_id: &'a str,
    goal_id: &'a str,
    stale_session: &'a str,
    holder: &'a str,
}

async fn adopt_holder<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    adoption: &Adoption<'_>,
) -> Result<(), HostError> {
    let Adoption {
        room_id,
        goal_id,
        stale_session,
        holder,
    } = *adoption;
    let _hold = gate.hold().await;
    let mut room = get_room_goals(host, room_id).await?;
    let Some(goal) = room.goals.iter_mut().find(|g| {
        g.id == goal_id
            && g.state == GoalState::Active
            && g.session.as_deref() == Some(stale_session)
    }) else {
        return Ok(());
    };
    goal.session = Some(holder.to_owned());
    goal.updated_at_ms = host.now_ms();
    put_room_goals(host, room_id, &room).await
}

pub(crate) async fn on_event<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    topic: &str,
    data: Value,
) {
    match topic {
        TOPIC_LINK_READY => register_link_allowlist(host).await,
        TOPIC_TRANSFERRED => {
            if let Ok(event) = decode::<TransferredEvent>(data) {
                let _ = handle_transferred(host, gate, event).await;
            }
        }
        _ => {}
    }
}

fn parse_goal_hold(hold: &TransferredHold) -> Option<(String, String)> {
    if hold.kind != "goal" {
        return None;
    }
    if let (Some(rid), Some(gid)) = (
        hold.metadata.get("room_id").and_then(Value::as_str),
        hold.metadata.get("goal_id").and_then(Value::as_str),
    ) && !rid.is_empty()
        && !gid.is_empty()
    {
        return Some((rid.to_owned(), gid.to_owned()));
    }
    let (rid, gid) = hold.id.split_once(':')?;
    if rid.is_empty() || gid.is_empty() {
        return None;
    }
    Some((rid.to_owned(), gid.to_owned()))
}

pub(crate) async fn handle_transferred<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    event: TransferredEvent,
) -> Result<(), HostError> {
    for hold in &event.holds {
        let Some((room_id, goal_id)) = parse_goal_hold(hold) else {
            continue;
        };
        transfer_single_goal(host, gate, &room_id, &goal_id, &event.to_session_id).await?;
    }
    Ok(())
}

async fn transfer_single_goal<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    goal_id: &str,
    to_session: &str,
) -> Result<(), HostError> {
    let tree = load_room_tree(host, room_id).await?;
    let to_is_root = tree.as_ref().is_some_and(|t| t.is_root(to_session));
    let action = {
        let _hold = gate.hold().await;
        let mut room = get_room_goals(host, room_id).await?;
        let action =
            apply_transfer_goal(&mut room, goal_id, to_session, to_is_root, host.now_ms());
        put_room_goals(host, room_id, &room).await?;
        action
    };
    apply_transfer_action(host, room_id, action).await
}

async fn apply_transfer_action<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    action: TransferAction,
) -> Result<(), HostError> {
    match action {
        TransferAction::None => Ok(()),
        TransferAction::Release { session, goal_id } => {
            resp_release(host, &session, room_id, &goal_id).await
        }
        TransferAction::Folded {
            session,
            folded_goal_id,
            parent_goal_id,
        } => {
            resp_release(host, &session, room_id, &folded_goal_id).await?;
            resp_progress(host, &session, room_id, &parent_goal_id, None).await
        }
    }
}
