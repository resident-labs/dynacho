use dyna_caller::CallerPolicy;
use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::domain::{
    self, HoldAction, OpCtx, TransferAction, apply_done, apply_item, apply_set,
    apply_transfer_goal, ended_goal_error, filter_and_sort_list, recent_journal,
    resolve_goal_index, validate_client_id, validate_non_empty,
};
use crate::host::{Host, HostError, decode, encode};
use crate::integrations::{
    load_room_tree, register_link_allowlist, resp_hold, resp_progress, resp_release,
};
use crate::manifest::{SERVICE, TOPIC_LINK_READY, TOPIC_TRANSFERRED};
use crate::models::{
    DoneGoalReq, GOAL_DETAIL_LIMIT, GoalJournalEntry, GoalState, ItemGoalReq, ItemGoalRes,
    JournalGoalReq, JournalGoalRes, LinkEnvelope, ListGoalsReq, ListGoalsRes, ReplayRecord,
    SetGoalReq, SetGoalRes, TransferredEvent, TransferredHold,
};
use crate::store::{
    MAX_CAS_ATTEMPTS, NS_JOURNAL, NS_REPLAYS, NS_ROOM, cas_exhausted, commit_batch, get_journal,
    get_replay, get_room_goals, is_cas_conflict, journal_key, put_op, replay_key, room_key,
};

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
        "set" => encode(&handle_set(host, decode(input)?).await?),
        "item" => encode(&handle_item(host, decode(input)?).await?),
        "done" => {
            handle_done(host, decode(input)?).await?;
            Ok(json!({}))
        }
        "journal" => encode(&handle_journal(host, decode(input)?).await?),
        "list" => encode(&handle_list(host, decode(input)?).await?),
        "link_goal" => handle_link_goal(host, decode(input)?).await,
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

async fn handle_link_goal<H: Host + ?Sized>(
    host: &H,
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
        "set" => encode(&handle_set(host, decode(stamped)?).await?),
        "item" => encode(&handle_item(host, decode(stamped)?).await?),
        "done" => {
            handle_done(host, decode(stamped)?).await?;
            Ok(json!({}))
        }
        "journal" => encode(&handle_journal(host, decode(stamped)?).await?),
        "list" => encode(&handle_list(host, decode(stamped)?).await?),
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported goal action '{other}'"),
        )),
    }
}

async fn handle_set<H: Host + ?Sized>(
    host: &H,
    req: SetGoalReq,
) -> Result<SetGoalRes, HostError> {
    require_room_id(&req.room_id)?;
    let client_id = validate_client_id(req.client_id.as_deref())?;
    let actor = actor_principal(req.actor_session.as_deref());
    let is_create = req.goal.as_deref().is_none_or(|s| s.trim().is_empty());
    let replay_caller = actor.session_id().unwrap_or("owner");
    let tree = load_room_tree(host, &req.room_id).await?;

    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_v = get_room_goals(host, &req.room_id).await?;
        if is_create
            && let Some(ref cid) = client_id
            && let Some(replay) = get_replay(host, &req.room_id, replay_caller, cid).await?
            && let Some(existing) = room_v
                .value
                .goals
                .iter()
                .find(|g| g.id == replay.value.goal_id)
        {
            return Ok(SetGoalRes {
                goal: existing.clone(),
            });
        }
        let ctx = OpCtx {
            tree: tree.as_ref(),
            actor: &actor,
            now_ms: host.now_ms(),
        };
        let outcome = apply_set(&mut room_v.value, &req, &ctx)?;
        let mut ops = vec![put_op(
            NS_ROOM,
            room_key(&req.room_id),
            &room_v.value,
            Some(room_v.version),
        )?];
        if is_create && let Some(ref cid) = client_id {
            let rec = ReplayRecord {
                goal_id: outcome.goal.id.clone(),
            };
            ops.push(put_op(
                NS_REPLAYS,
                replay_key(&req.room_id, replay_caller, cid),
                &rec,
                Some(0),
            )?);
        }
        match commit_batch(host, ops).await {
            Ok(_) => {
                apply_hold_action(host, &req.room_id, outcome.hold_action).await?;
                return Ok(SetGoalRes { goal: outcome.goal });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("set"))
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
    req: ItemGoalReq,
) -> Result<ItemGoalRes, HostError> {
    require_room_id(&req.room_id)?;
    let actor = actor_principal(req.actor_session.as_deref());
    let tree = load_room_tree(host, &req.room_id).await?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_v = get_room_goals(host, &req.room_id).await?;
        let ctx = OpCtx {
            tree: tree.as_ref(),
            actor: &actor,
            now_ms: host.now_ms(),
        };
        let (item, progress) = apply_item(&mut room_v.value, &req, &ctx)?;
        let op = put_op(
            NS_ROOM,
            room_key(&req.room_id),
            &room_v.value,
            Some(room_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => {
                if let Some((session, goal_id)) = progress {
                    resp_progress(host, &session, &req.room_id, &goal_id, None).await?;
                }
                return Ok(ItemGoalRes { item });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("item"))
}

async fn handle_done<H: Host + ?Sized>(host: &H, req: DoneGoalReq) -> Result<(), HostError> {
    require_room_id(&req.room_id)?;
    let actor = actor_principal(req.actor_session.as_deref());
    let tree = load_room_tree(host, &req.room_id).await?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_v = get_room_goals(host, &req.room_id).await?;
        let ctx = OpCtx {
            tree: tree.as_ref(),
            actor: &actor,
            now_ms: host.now_ms(),
        };
        let release = apply_done(&mut room_v.value, &req, &ctx)?;
        let op = put_op(
            NS_ROOM,
            room_key(&req.room_id),
            &room_v.value,
            Some(room_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => {
                if let Some((session, goal_id)) = release {
                    resp_release(host, &session, &req.room_id, &goal_id).await?;
                }
                return Ok(());
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("done"))
}

async fn handle_journal<H: Host + ?Sized>(
    host: &H,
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
        let room_v = get_room_goals(host, &req.room_id).await?;
        let idx = resolve_goal_index(&room_v.value.goals, req.goal.as_deref(), &actor)?;
        let goal_id = &room_v.value.goals[idx].id;
        let journal_v = get_journal(host, &req.room_id, goal_id).await?;
        return Ok(recent_journal(&journal_v.value.entries));
    };
    let text = validate_non_empty(Some(raw_text), GOAL_DETAIL_LIMIT, "text")?;
    let tree = load_room_tree(host, &req.room_id).await?;
    append_journal_entry(host, &req, &actor, tree.as_ref(), &text).await
}

async fn append_journal_entry<H: Host + ?Sized>(
    host: &H,
    req: &JournalGoalReq,
    actor: &Principal,
    tree: Option<&domain::RoomTreeSnapshot>,
    text: &str,
) -> Result<JournalGoalRes, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_v = get_room_goals(host, &req.room_id).await?;
        let idx = resolve_goal_index(&room_v.value.goals, req.goal.as_deref(), actor)?;
        if room_v.value.goals[idx].state != GoalState::Active {
            return Err(ended_goal_error(
                &room_v.value.goals,
                &room_v.value.goals[idx],
                actor,
            ));
        }
        if let Some(t) = tree {
            t.check_tend(actor, room_v.value.goals[idx].session.as_deref())?;
        }
        let goal_id = room_v.value.goals[idx].id.clone();
        let holder = room_v.value.goals[idx].session.clone();
        let mut journal_v = get_journal(host, &req.room_id, &goal_id).await?;
        let now = host.now_ms();
        journal_v.value.entries.push(GoalJournalEntry {
            text: text.to_owned(),
            created_at_ms: now,
        });
        room_v.value.goals[idx].updated_at_ms = now;
        let ops = vec![
            put_op(
                NS_ROOM,
                room_key(&req.room_id),
                &room_v.value,
                Some(room_v.version),
            )?,
            put_op(
                NS_JOURNAL,
                journal_key(&req.room_id, &goal_id),
                &journal_v.value,
                Some(journal_v.version),
            )?,
        ];
        match commit_batch(host, ops).await {
            Ok(_) => {
                if let Some(session) = holder {
                    resp_progress(host, &session, &req.room_id, &goal_id, None).await?;
                }
                return Ok(recent_journal(&journal_v.value.entries));
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("journal"))
}

async fn handle_list<H: Host + ?Sized>(
    host: &H,
    req: ListGoalsReq,
) -> Result<ListGoalsRes, HostError> {
    require_room_id(&req.room_id)?;
    let room_v = get_room_goals(host, &req.room_id).await?;
    let tree = load_room_tree(host, &req.room_id).await?;
    let root_id = tree.as_ref().and_then(|t| t.tree.root());
    let goals = filter_and_sort_list(&room_v.value.goals, req.session.as_deref(), root_id, req.all);
    Ok(ListGoalsRes { goals })
}

pub(crate) async fn on_event<H: Host + ?Sized>(host: &H, topic: &str, data: Value) {
    match topic {
        TOPIC_LINK_READY => register_link_allowlist(host).await,
        TOPIC_TRANSFERRED => {
            if let Ok(event) = decode::<TransferredEvent>(data) {
                let _ = handle_transferred(host, event).await;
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
    event: TransferredEvent,
) -> Result<(), HostError> {
    for hold in &event.holds {
        let Some((room_id, goal_id)) = parse_goal_hold(hold) else {
            continue;
        };
        transfer_single_goal(host, &room_id, &goal_id, &event.to_session_id).await?;
    }
    Ok(())
}

async fn transfer_single_goal<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    goal_id: &str,
    to_session: &str,
) -> Result<(), HostError> {
    let tree = load_room_tree(host, room_id).await?;
    let to_is_root = tree.as_ref().is_some_and(|t| t.is_root(to_session));
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut room_v = get_room_goals(host, room_id).await?;
        let action = apply_transfer_goal(
            &mut room_v.value,
            goal_id,
            to_session,
            to_is_root,
            host.now_ms(),
        );
        let op = put_op(
            NS_ROOM,
            room_key(room_id),
            &room_v.value,
            Some(room_v.version),
        )?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => {
                apply_transfer_action(host, room_id, action).await?;
                return Ok(());
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("transfer_goal"))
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
