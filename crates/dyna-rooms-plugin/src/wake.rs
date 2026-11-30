use std::collections::{BTreeMap, HashMap, HashSet};

use dyna_room::deliver::{final_replies, posts_for_replies};
use dyna_room::render::{render_post, render_turn_ended};
use dyna_room::settle::{PendingChildWork, SettleInput, SettleOutput, settle_turn};
use dyna_room::types::{
    Conversation, Delivery, DeliveryState, PostCreated, PostEvent, Principal, ReplyChannel,
    SessionId, SessionState, SessionWaiting, Surface, TurnCause, TurnOutcome,
};
use dyna_room::waiting::{HandlerRunState, WaitFact, session_waits};
use nacho_contracts::agent::{
    LoopPhase, PreModelMessage, PreModelPayload, ResumeReq, RunTurnReq, TurnRes,
};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{
    ID, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_ROOMS_TICK, TOPIC_SESSION_STEP,
    TOPIC_SESSION_TURN_SETTLED,
};
use crate::models::{
    ActiveTurn, BridgePreModelRes, FeedEntry, RoomTree, SessionRecord, SessionRuntime, SteerItem,
};
use crate::resp::{self, RespHold};
use crate::store::{
    self, MAX_CAS_ATTEMPTS, NS_META, NS_SESS, cas_exhausted, commit_batch, generate_id, get_meta,
    get_room_ids, get_sess, get_session_room, get_tree, is_cas_conflict, put_op, room_key,
    sess_key,
};

pub(crate) struct SettleRequest {
    pub room_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub outcome: TurnOutcome,
    pub cause: TurnCause,
    pub final_text: String,
    pub error: String,
}

pub(crate) async fn on_pre_model_local<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    mut payload: PreModelPayload,
) -> Result<PreModelPayload, HostError> {
    let Some(room_id) = get_session_room(host, &payload.session_id).await? else {
        return Ok(payload);
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(tree_v) = get_tree(host, &room_id).await? else {
            return Ok(payload);
        };
        let mut rt_v = get_sess(host, &payload.session_id).await?;
        let Some(msg) =
            diff_live_context(host, &tree_v.value, &payload.session_id, &mut rt_v.value).await?
        else {
            return Ok(payload);
        };
        let ops = vec![put_op(
            NS_SESS,
            sess_key(&payload.session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                payload.append.push(msg);
                return Ok(payload);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("on_pre_model_local"))
}

pub(crate) async fn on_pre_model_bridge<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    payload: PreModelPayload,
) -> Result<BridgePreModelRes, HostError> {
    let Some(room_id) = get_session_room(host, &payload.session_id).await? else {
        return Ok(BridgePreModelRes { append: Vec::new() });
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_pre_model_bridge(host, &room_id, &payload).await {
            Ok(res) => return Ok(res),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("on_pre_model_bridge"))
}

async fn try_pre_model_bridge<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    payload: &PreModelPayload,
) -> Result<BridgePreModelRes, HostError> {
    let Some(tree_v) = get_tree(host, room_id).await? else {
        return Ok(BridgePreModelRes { append: Vec::new() });
    };
    let mut rt_v = get_sess(host, &payload.session_id).await?;
    let mut append = Vec::new();
    let mut dirty = false;
    if let Some(msg) =
        diff_live_context(host, &tree_v.value, &payload.session_id, &mut rt_v.value).await?
    {
        append.push(msg);
        dirty = true;
    }
    if let Some(active) = rt_v.value.active_turn.clone() {
        let steers = claim_pending_steers(host, room_id, &mut rt_v.value, &active.turn_id).await?;
        if !steers.is_empty() {
            dirty = true;
            for item in steers {
                append.push(PreModelMessage {
                    content: item.prompt,
                    images: item.images,
                    visible: true,
                });
            }
        }
    }
    if dirty {
        let ops = vec![put_op(
            NS_SESS,
            sess_key(&payload.session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        commit_batch(host, ops).await?;
    }
    Ok(BridgePreModelRes { append })
}

async fn diff_live_context<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    session_id: &str,
    rt: &mut SessionRuntime,
) -> Result<Option<PreModelMessage>, HostError> {
    let live = render_live_context(host, room_tree, session_id).await?;
    if live.is_empty() || live == rt.last_context {
        return Ok(None);
    }
    rt.last_context = live.clone();
    Ok(Some(PreModelMessage {
        content: live,
        images: Vec::new(),
        visible: false,
    }))
}

pub(crate) async fn steer_local_session<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rt_v = get_sess(host, session_id).await?;
        let Some(active) = rt_v.value.active_turn.clone() else {
            return Ok(());
        };
        let items = claim_pending_steers(host, room_id, &mut rt_v.value, &active.turn_id).await?;
        if items.is_empty() {
            return Ok(());
        }
        let ops = vec![put_op(
            NS_SESS,
            sess_key(session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                deliver_local_steers(host, session_id, &items).await;
                return Ok(());
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("steer_local_session"))
}

async fn deliver_local_steers<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    items: &[SteerItem],
) {
    for item in items {
        let req = json!({
            "session_id": session_id,
            "prompt": &item.prompt,
            "images": &item.images,
            "id": &item.id
        });
        let _ = host.call(services::LOOP, "steer", req).await;
    }
}

async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    rt: &mut SessionRuntime,
    turn_id: &str,
) -> Result<Vec<SteerItem>, HostError> {
    let mut items: Vec<SteerItem> = std::mem::take(&mut rt.queued_steers);
    let min_seq = rt
        .open_deliveries
        .iter()
        .filter(|d| d.state == DeliveryState::Pending)
        .map(|d| d.seq)
        .min();
    let Some(min_seq) = min_seq else {
        return Ok(items);
    };
    let feed = store::read_feed(host, room_id, min_seq.saturating_sub(1), None).await?;
    let by_seq: HashMap<u64, &FeedEntry> = feed.iter().map(|e| (e.seq, e)).collect();
    for delivery in &mut rt.open_deliveries {
        if delivery.state != DeliveryState::Pending {
            continue;
        }
        delivery.state = DeliveryState::Taken;
        delivery.turn = Some(turn_id.to_owned());
        delivery.queue = None;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            items.push(SteerItem {
                prompt: render_post(&entry.post),
                images: Vec::new(),
                id: Some(entry.id.clone()),
            });
        }
    }
    Ok(items)
}

async fn render_live_context<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    session_id: &str,
) -> Result<String, HostError> {
    if room_tree
        .sessions
        .get(session_id)
        .is_some_and(|s| s.behavior.isolated_context)
    {
        return Ok(String::new());
    }
    let mut sections = Vec::new();
    if let Some(contacts) = format_contacts(room_tree, session_id) {
        sections.push(contacts);
    }
    let holds = resp::list_holds(host, session_id).await?;
    if !holds.is_empty() {
        let labels: Vec<String> = holds
            .iter()
            .map(|h| {
                if h.label.is_empty() {
                    h.id.clone()
                } else {
                    format!("{} ({})", h.id, h.label)
                }
            })
            .collect();
        sections.push(format!("Holds: {}", labels.join(", ")));
    }
    let waits = compute_waits(host, room_tree).await?;
    if let Some(wait) = waits.get(session_id) {
        sections.push(format!("Waiting: {}", wait.label()));
    }
    Ok(sections.join("\n"))
}

fn format_contacts(room_tree: &RoomTree, session_id: &str) -> Option<String> {
    let me = room_tree.sessions.get(session_id)?;
    let parent_name = me
        .parent
        .as_deref()
        .and_then(|pid| room_tree.sessions.get(pid))
        .map(|p| p.name.as_str())
        .unwrap_or("owner");
    let children: Vec<&str> = room_tree
        .sessions
        .values()
        .filter(|s| s.state != SessionState::Closed && s.parent.as_deref() == Some(session_id))
        .map(|s| s.name.as_str())
        .collect();
    if children.is_empty() {
        Some(format!("Contacts: you={}, parent={parent_name}", me.name))
    } else {
        Some(format!(
            "Contacts: you={}, parent={parent_name}, children={}",
            me.name,
            children.join(", ")
        ))
    }
}

enum WakeAction {
    Start {
        turn_id: String,
        prompt: String,
        step_budget: Option<u32>,
    },
    Resume {
        turn_id: String,
        step_budget: Option<u32>,
    },
}

enum SliceStop {
    Continue,
    Park,
    Closed,
}

pub(crate) async fn wake_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let Some(action) = claim_turn(host, room_id, session_id).await? else {
        return Ok(());
    };
    let (turn_id, step_budget, initial) = run_initial_slice(state, host, session_id, action).await;
    let settled = drive_turn_slices(host, room_id, session_id, (&turn_id, step_budget), initial).await?;
    let Some((outcome, final_text, error)) = settled else {
        return Ok(());
    };
    let settle_req = SettleRequest {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        turn_id,
        outcome,
        cause: TurnCause::None,
        final_text,
        error,
    };
    let _ = settle_active_turn(state, host, settle_req).await?;
    Ok(())
}

async fn run_initial_slice<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
    action: WakeAction,
) -> (String, Option<u32>, Result<TurnRes, HostError>) {
    match action {
        WakeAction::Start {
            turn_id,
            prompt,
            step_budget,
        } => {
            let req = RunTurnReq {
                session_id: session_id.to_owned(),
                prompt,
                images: Vec::new(),
                model_config: state
                    .config
                    .model_config
                    .clone()
                    .unwrap_or_else(default_model_config),
                max_steps: 12,
                step_budget,
            };
            let res = execute_run_turn(host, &req).await;
            (turn_id, step_budget, res)
        }
        WakeAction::Resume {
            turn_id,
            step_budget,
        } => {
            let req = ResumeReq {
                session_id: session_id.to_owned(),
                step_budget,
            };
            let res = execute_resume_turn(host, &req).await;
            (turn_id, step_budget, res)
        }
    }
}

async fn drive_turn_slices<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    turn_meta: (&str, Option<u32>),
    mut slice_res: Result<TurnRes, HostError>,
) -> Result<Option<(TurnOutcome, String, String)>, HostError> {
    let (turn_id, step_budget) = turn_meta;
    loop {
        let turn = match slice_res {
            Ok(turn) => turn,
            Err(err) => return Ok(Some((TurnOutcome::Failed, String::new(), err.message))),
        };
        if step_budget.is_some() {
            emit_session_step(host, room_id, session_id, turn_id, &turn).await;
        }
        match turn.phase {
            LoopPhase::Completed { answer } => {
                return Ok(Some((TurnOutcome::Completed, answer, String::new())));
            }
            LoopPhase::Failed { error } => {
                return Ok(Some((TurnOutcome::Failed, String::new(), error)));
            }
            LoopPhase::PendingModel | LoopPhase::PendingExec { .. } => {
                match check_slice_stop(host, room_id, session_id).await? {
                    SliceStop::Closed => return Ok(None),
                    SliceStop::Park => {
                        park_active_turn(host, session_id, turn_id, turn.step).await?;
                        return Ok(None);
                    }
                    SliceStop::Continue => {
                        let req = ResumeReq {
                            session_id: session_id.to_owned(),
                            step_budget,
                        };
                        slice_res = execute_resume_turn(host, &req).await;
                    }
                }
            }
            LoopPhase::Idle => {
                return Ok(Some((TurnOutcome::Stopped, String::new(), String::new())));
            }
        }
    }
}

async fn emit_session_step<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    turn_id: &str,
    turn: &TurnRes,
) {
    let _ = host
        .emit(
            TOPIC_SESSION_STEP,
            json!({
                "room_id": room_id,
                "session_id": session_id,
                "turn_id": turn_id,
                "step": turn.step,
                "tool_calls": turn.steps_executed,
                "usage": json!({}),
                "at_ms": host.now_ms(),
            }),
        )
        .await;
}

async fn check_slice_stop<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<SliceStop, HostError> {
    let Some(meta_v) = get_meta(host, room_id).await? else {
        return Ok(SliceStop::Closed);
    };
    let Some(tree_v) = get_tree(host, room_id).await? else {
        return Ok(SliceStop::Closed);
    };
    let Some(sess) = tree_v.value.sessions.get(session_id) else {
        return Ok(SliceStop::Closed);
    };
    if sess.state == SessionState::Closed {
        return Ok(SliceStop::Closed);
    }
    let rt_v = get_sess(host, session_id).await?;
    if meta_v.value.paused || rt_v.value.paused {
        return Ok(SliceStop::Park);
    }
    Ok(SliceStop::Continue)
}

async fn park_active_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: &str,
    steps_completed: u32,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rt_v = get_sess(host, session_id).await?;
        let Some(active) = rt_v.value.active_turn.as_mut() else {
            return Ok(());
        };
        if active.turn_id != turn_id {
            return Ok(());
        }
        active.parked = true;
        active.steps_completed = steps_completed;
        let ops = vec![put_op(
            NS_SESS,
            sess_key(session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("park_active_turn"))
}

async fn claim_turn<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<WakeAction>, HostError> {
    let turn_id = generate_id("turn")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_claim_turn(host, room_id, session_id, &turn_id).await {
            Ok(claimed) => return Ok(claimed),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("claim_turn"))
}

async fn try_claim_turn<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    turn_id: &str,
) -> Result<Option<WakeAction>, HostError> {
    let Some(meta_v) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree_v) = get_tree(host, room_id).await? else {
        return Ok(None);
    };
    if meta_v.value.paused {
        return Ok(None);
    }
    let Some(sess) = tree_v.value.sessions.get(session_id) else {
        return Ok(None);
    };
    if sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(None);
    }
    let step_budget = sess.step_budget.filter(|&n| n > 0);
    let mut rt_v = get_sess(host, session_id).await?;
    if rt_v.value.paused {
        return Ok(None);
    }
    if rt_v.value.active_turn.is_some() {
        return try_unpark_turn(host, session_id, &mut rt_v, step_budget).await;
    }
    if !has_pending_wake(&rt_v.value) {
        return Ok(None);
    }
    claim_fresh_turn(
        host,
        (room_id, session_id, turn_id),
        meta_v.value.feed_seq,
        step_budget,
        &mut rt_v,
    )
    .await
}

async fn try_unpark_turn<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    rt_v: &mut store::Versioned<SessionRuntime>,
    step_budget: Option<u32>,
) -> Result<Option<WakeAction>, HostError> {
    let Some(active) = rt_v.value.active_turn.as_mut() else {
        return Ok(None);
    };
    if !active.parked {
        return Ok(None);
    }
    let resumed_id = active.turn_id.clone();
    active.parked = false;
    let ops = vec![put_op(
        NS_SESS,
        sess_key(session_id),
        &rt_v.value,
        Some(rt_v.version),
    )?];
    commit_batch(host, ops).await?;
    Ok(Some(WakeAction::Resume {
        turn_id: resumed_id,
        step_budget,
    }))
}

async fn claim_fresh_turn<H: Host + ?Sized>(
    host: &H,
    ids: (&str, &str, &str),
    feed_seq: u64,
    step_budget: Option<u32>,
    rt_v: &mut store::Versioned<SessionRuntime>,
) -> Result<Option<WakeAction>, HostError> {
    let (room_id, session_id, turn_id) = ids;
    let items = claim_pending_steers(host, room_id, &mut rt_v.value, turn_id).await?;
    rt_v.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: host.now_ms(),
        start_feed_seq: feed_seq,
        post_ids: Vec::new(),
        ended_posts: Vec::new(),
        parked: false,
        steps_completed: 0,
    });
    let ops = vec![put_op(
        NS_SESS,
        sess_key(session_id),
        &rt_v.value,
        Some(rt_v.version),
    )?];
    commit_batch(host, ops).await?;
    let prompt = items
        .into_iter()
        .map(|i| i.prompt)
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(Some(WakeAction::Start {
        turn_id: turn_id.to_owned(),
        prompt,
        step_budget,
    }))
}

async fn execute_run_turn<H: Host + ?Sized>(
    host: &H,
    req: &RunTurnReq,
) -> Result<TurnRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "run_turn", req).await {
        Ok(res) => Ok(res),
        Err(err) if err.code == "service_not_found" => {
            call_json::<_, _, TurnRes>(host, services::LOOP, "run_turn", req).await
        }
        Err(err) => Err(err),
    }
}

async fn execute_resume_turn<H: Host + ?Sized>(
    host: &H,
    req: &ResumeReq,
) -> Result<TurnRes, HostError> {
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "resume", req).await {
        Ok(res) => Ok(res),
        Err(err) if err.code == "service_not_found" => {
            call_json::<_, _, TurnRes>(host, services::LOOP, "resume", req).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn settle_active_turn<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: SettleRequest,
) -> Result<SettleOutput, HostError> {
    let reply_seed = generate_id("evt")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_settle_active_turn(host, &req, &reply_seed).await {
            Ok(outcome) => {
                if !outcome.paused {
                    for target in outcome.targets.to_wake {
                        let _ = host.spawn_wake(req.room_id.clone(), target);
                    }
                    for target in outcome.targets.to_steer {
                        let _ = host.spawn_steer(req.room_id.clone(), target);
                    }
                }
                if let Some(parent_id) = outcome.parent.as_deref() {
                    let _ = resp::progress_child(host, parent_id, &req.session_id).await;
                }
                emit_turn_settled(host, &req).await;
                return Ok(outcome.out);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("settle_active_turn"))
}

struct SettleCommit {
    out: SettleOutput,
    paused: bool,
    targets: ReplyTargets,
    parent: Option<SessionId>,
}

async fn try_settle_active_turn<H: Host + ?Sized>(
    host: &H,
    req: &SettleRequest,
    reply_seed: &str,
) -> Result<SettleCommit, HostError> {
    let mut meta_v = get_meta(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room not found"))?;
    let tree_v = get_tree(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    let mut rt_v = get_sess(host, &req.session_id).await?;
    let active = rt_v.value.active_turn.take();
    let meta = settle_meta(&tree_v.value, req);
    let settle_in =
        build_settle_input(host, &tree_v.value, &rt_v.value, active.as_ref(), &meta).await?;
    let out = settle_turn(&mut rt_v.value.open_deliveries, &settle_in);
    rt_v.value.replies_owed = out.next_owed.clone();
    rt_v.value.last_activity_ms = host.now_ms();
    let reply_text = out
        .waiting_notice
        .clone()
        .unwrap_or_else(|| render_turn_ended(req.outcome, &req.final_text, &req.error));
    let batch = FinalReplyBatch {
        from_session: &req.session_id,
        replies: &out.replies,
        text: &reply_text,
        reply_seed,
    };
    let mut ops = Vec::new();
    let mut targets = deliver_final_replies(host, &mut meta_v, &batch, &mut ops).await?;
    ops.push(put_op(
        NS_SESS,
        sess_key(&req.session_id),
        &rt_v.value,
        Some(rt_v.version),
    )?);
    if !rt_v.value.paused && has_pending_wake(&rt_v.value) {
        targets.to_wake.push(req.session_id.clone());
    }
    filter_handler_targets(&tree_v.value, &mut targets);
    commit_batch(host, ops).await?;
    let parent = tree_v
        .value
        .sessions
        .get(&req.session_id)
        .and_then(|s| s.parent.clone());
    Ok(SettleCommit {
        out,
        paused: meta_v.value.paused,
        targets,
        parent,
    })
}

fn filter_handler_targets(room_tree: &RoomTree, targets: &mut ReplyTargets) {
    targets
        .to_wake
        .retain(|id| !room_tree.sessions.get(id).is_some_and(SessionRecord::has_handler));
    targets
        .to_steer
        .retain(|id| !room_tree.sessions.get(id).is_some_and(SessionRecord::has_handler));
}

async fn emit_turn_settled<H: Host + ?Sized>(host: &H, req: &SettleRequest) {
    if !matches!(req.outcome, TurnOutcome::Completed | TurnOutcome::Failed) {
        return;
    }
    let _ = host
        .emit(
            TOPIC_SESSION_TURN_SETTLED,
            json!({
                "room_id": req.room_id,
                "session_id": req.session_id,
                "turn_id": req.turn_id,
                "outcome": req.outcome,
                "final_text": req.final_text,
                "error": req.error,
                "usage": json!({}),
            }),
        )
        .await;
}

fn settle_meta<'a>(room_tree: &RoomTree, req: &'a SettleRequest) -> SettleMeta<'a> {
    let sess = room_tree.sessions.get(&req.session_id);
    SettleMeta {
        req,
        sess_name: sess
            .map(|s| s.name.clone())
            .unwrap_or_else(|| req.session_id.clone()),
        no_reply_posts: sess.is_some_and(SessionRecord::is_handler_managed),
    }
}

fn has_pending_wake(rt: &SessionRuntime) -> bool {
    rt.open_deliveries
        .iter()
        .any(|d| d.state == DeliveryState::Pending && d.wake)
}

struct SettleMeta<'a> {
    req: &'a SettleRequest,
    sess_name: String,
    no_reply_posts: bool,
}

async fn load_turn_posts<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    active: Option<&ActiveTurn>,
) -> Result<Vec<PostEvent>, HostError> {
    let post_ids: HashSet<&str> = active
        .map(|a| a.post_ids.iter().map(String::as_str).collect())
        .unwrap_or_default();
    if post_ids.is_empty() {
        return Ok(Vec::new());
    }
    let after_seq = active.map_or(0, |a| a.start_feed_seq);
    let entries = store::read_feed(host, room_id, after_seq, None).await?;
    Ok(entries
        .into_iter()
        .filter(|e| post_ids.contains(e.id.as_str()))
        .map(|e| PostEvent {
            id: e.id,
            seq: e.seq,
            from: e.from,
            post: e.post,
        })
        .collect())
}

async fn build_settle_input<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    rt: &SessionRuntime,
    active: Option<&ActiveTurn>,
    meta: &SettleMeta<'_>,
) -> Result<SettleInput, HostError> {
    let turn_posts = load_turn_posts(host, &meta.req.room_id, active).await?;
    let waits = compute_waits(host, room_tree).await?;
    let child_at_work = find_child_at_work(host, room_tree, &meta.req.session_id).await?;
    let holds = resp::list_holds(host, &meta.req.session_id).await?;
    let shell_jobs = holds.iter().filter(|h| resp::is_job_kind(&h.kind)).count();
    Ok(SettleInput {
        session: meta.req.session_id.clone(),
        session_name: meta.sess_name.clone(),
        turn_id: meta.req.turn_id.clone(),
        outcome: meta.req.outcome,
        cause: meta.req.cause,
        final_text: meta.req.final_text.clone(),
        deferred_retry: false,
        no_reply_posts: meta.no_reply_posts,
        shell_jobs,
        unread_seqs: HashSet::new(),
        turn_posts,
        ended_posts: active.map(|a| a.ended_posts.clone()).unwrap_or_default(),
        current_wait: waits.get(&meta.req.session_id).cloned(),
        child_at_work,
        previous_owed: rt.replies_owed.clone(),
    })
}

struct FinalReplyBatch<'a> {
    from_session: &'a str,
    replies: &'a [dyna_room::types::FinalReply],
    text: &'a str,
    reply_seed: &'a str,
}

#[derive(Default)]
struct ReplyTargets {
    to_wake: Vec<SessionId>,
    to_steer: Vec<SessionId>,
}

async fn deliver_final_replies<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<crate::models::RoomMeta>,
    batch: &FinalReplyBatch<'_>,
    ops: &mut Vec<nacho_contracts::storage::KvBatchOp>,
) -> Result<ReplyTargets, HostError> {
    if batch.text.is_empty() {
        return Ok(ReplyTargets::default());
    }
    let mut target_cache: BTreeMap<SessionId, store::Versioned<SessionRuntime>> = BTreeMap::new();
    let mut targets = ReplyTargets::default();
    let mut meta_changed = false;
    for (idx, reply) in batch.replies.iter().enumerate() {
        let Some(target) = reply.reply.target.as_ref().filter(|_| reply.posted.is_empty()) else {
            continue;
        };
        let event_id = format!("{}_{idx}", batch.reply_seed);
        let seq = append_reply_feed(host, meta_v, batch, (&event_id, target, &reply.reply.home))
            .await?;
        meta_changed = true;
        if let Some(target_id) = target.session_id() {
            queue_reply_delivery(host, &mut target_cache, &mut targets, target_id, seq).await?;
        }
    }
    if meta_changed {
        ops.push(put_op(
            NS_META,
            room_key(&meta_v.value.id),
            &meta_v.value,
            Some(meta_v.version),
        )?);
    }
    for (sid, rt) in target_cache {
        ops.push(put_op(NS_SESS, sess_key(&sid), &rt.value, Some(rt.version))?);
    }
    Ok(targets)
}

async fn append_reply_feed<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<crate::models::RoomMeta>,
    batch: &FinalReplyBatch<'_>,
    reply_meta: (&str, &Principal, &Conversation),
) -> Result<u64, HostError> {
    let (event_id, target, home) = reply_meta;
    let entry = FeedEntry {
        id: event_id.to_owned(),
        seq: meta_v.value.feed_seq + 1,
        from: Principal::session(batch.from_session),
        surface: Surface::Session,
        post: PostCreated {
            text: batch.text.to_owned(),
            home: home.clone(),
            mentions: vec![target.clone()],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
        },
        created_at_ms: host.now_ms(),
    };
    let room_id = meta_v.value.id.clone();
    store::append_feed_reconciling(host, &room_id, meta_v, &entry).await
}

async fn queue_reply_delivery<H: Host + ?Sized>(
    host: &H,
    cache: &mut BTreeMap<SessionId, store::Versioned<SessionRuntime>>,
    targets: &mut ReplyTargets,
    target_id: &str,
    seq: u64,
) -> Result<(), HostError> {
    if !cache.contains_key(target_id) {
        cache.insert(target_id.to_owned(), get_sess(host, target_id).await?);
    }
    if let Some(target_rt) = cache.get_mut(target_id) {
        target_rt.value.open_deliveries.push(Delivery {
            seq,
            to: Principal::session(target_id),
            surface: Surface::Session,
            reply: ReplyChannel::none(),
            wake: true,
            state: DeliveryState::Pending,
            turn: None,
            queue: None,
            meant_for: None,
            why: String::new(),
        });
        if target_rt.value.active_turn.is_none()
            && !targets.to_wake.iter().any(|s| s == target_id)
        {
            targets.to_wake.push(target_id.to_owned());
        } else if target_rt.value.active_turn.is_some()
            && !targets.to_steer.iter().any(|s| s == target_id)
        {
            targets.to_steer.push(target_id.to_owned());
        }
    }
    Ok(())
}

async fn compute_waits<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
) -> Result<HashMap<SessionId, SessionWaiting>, HostError> {
    let mut facts = Vec::new();
    for sess in room_tree.sessions.values() {
        if sess.state == SessionState::Closed {
            continue;
        }
        let rt = get_sess(host, &sess.id).await?.value;
        let holds = resp::list_holds(host, &sess.id).await?;
        facts.push(wait_fact(sess, &rt, &holds));
    }
    Ok(session_waits(&facts))
}

fn wait_fact(sess: &SessionRecord, rt: &SessionRuntime, holds: &[RespHold]) -> WaitFact {
    let jobs = holds.iter().filter(|h| resp::is_job_kind(&h.kind)).count();
    let owner_pending = holds.iter().filter(|h| resp::is_owner_kind(&h.kind)).count();
    let handler = if sess.is_handler_managed() {
        if rt.active_turn.is_some() {
            HandlerRunState::Running {
                name: sess.name.clone(),
            }
        } else {
            HandlerRunState::Idle {
                name: sess.name.clone(),
            }
        }
    } else {
        HandlerRunState::None
    };
    WaitFact {
        id: sess.id.clone(),
        parent: sess.parent.clone(),
        name: sess.name.clone(),
        jobs,
        owner_pending,
        turn_running: rt.active_turn.is_some(),
        handler,
    }
}

async fn find_child_at_work<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    parent_id: &str,
) -> Result<Option<PendingChildWork>, HostError> {
    let mut names = Vec::new();
    for sess in room_tree.sessions.values() {
        if sess.state == SessionState::Closed || sess.parent.as_deref() != Some(parent_id) {
            continue;
        }
        let rt = get_sess(host, &sess.id).await?.value;
        if rt.active_turn.is_some() {
            names.push(sess.name.clone());
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    names.sort();
    Ok(Some(PendingChildWork {
        count: names.len(),
        min_name: names.into_iter().next().unwrap_or_default(),
    }))
}

const RESTART_NOTICE_TEXT: &str =
    "The host restarted and interrupted your previous turn. Continue your open work until done or blocked.";

pub(crate) async fn reconcile_startup<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
) -> Result<usize, HostError> {
    let rooms = get_room_ids(host).await?.value;
    let mut recovered_count = 0usize;
    for room_id in rooms {
        let Some(meta_v) = get_meta(host, &room_id).await? else {
            continue;
        };
        let Some(tree_v) = get_tree(host, &room_id).await? else {
            continue;
        };
        for sess in tree_v.value.sessions.values() {
            if sess.state == SessionState::Closed || sess.has_handler() {
                continue;
            }
            let rt = get_sess(host, &sess.id).await?.value;
            if let Some(active) = rt.active_turn {
                if active.parked {
                    if !meta_v.value.paused && !rt.paused {
                        let _ = host.spawn_wake(room_id.clone(), sess.id.clone());
                    }
                    continue;
                }
                if recover_orphaned_turn(host, &room_id, &sess.id).await? {
                    recovered_count += 1;
                }
            } else if !meta_v.value.paused && !rt.paused && has_pending_wake(&rt) {
                let _ = host.spawn_wake(room_id.clone(), sess.id.clone());
            }
        }
    }
    Ok(recovered_count)
}

type NoticeCtx<'a> = (&'a str, &'a str, &'a mut Option<u64>);

async fn recover_orphaned_turn<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let notice_event_id = generate_id("evt")?;
    let mut notice_seq = None;
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_recover_orphaned_turn(
            host,
            room_id,
            session_id,
            &notice_event_id,
            &mut notice_seq,
        )
        .await
        {
            Ok((recovered, should_wake)) => {
                if should_wake {
                    let _ = host.spawn_wake(room_id.to_owned(), session_id.to_owned());
                }
                return Ok(recovered);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("recover_orphaned_turn"))
}

async fn try_recover_orphaned_turn<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    notice_event_id: &str,
    notice_seq: &mut Option<u64>,
) -> Result<(bool, bool), HostError> {
    let Some(mut meta_v) = get_meta(host, room_id).await? else {
        return Ok((false, false));
    };
    let mut rt_v = get_sess(host, session_id).await?;
    if !rt_v.value.active_turn.as_ref().is_some_and(|a| !a.parked) {
        return Ok((false, false));
    }
    let Some(active) = rt_v.value.active_turn.take() else {
        return Ok((false, false));
    };
    let ctx = (session_id, notice_event_id, notice_seq);
    if active.post_ids.is_empty() && active.ended_posts.is_empty() {
        recover_unposted_orphan(host, &mut meta_v, &mut rt_v, &active, ctx).await
    } else {
        recover_posted_orphan(host, &mut meta_v, &mut rt_v, &active, ctx).await
    }
}

async fn recover_unposted_orphan<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<crate::models::RoomMeta>,
    rt_v: &mut store::Versioned<SessionRuntime>,
    active: &ActiveTurn,
    ctx: NoticeCtx<'_>,
) -> Result<(bool, bool), HostError> {
    let session_id = ctx.0;
    for d in &mut rt_v.value.open_deliveries {
        if d.state == DeliveryState::Taken && d.turn.as_deref() == Some(active.turn_id.as_str()) {
            d.state = DeliveryState::Pending;
            d.turn = None;
            d.queue = None;
            d.wake = true;
        }
    }
    append_restart_notice(host, meta_v, &mut rt_v.value, ctx).await?;
    rt_v.value.last_activity_ms = host.now_ms();
    let ops = vec![
        put_op(
            NS_META,
            room_key(&meta_v.value.id),
            &meta_v.value,
            Some(meta_v.version),
        )?,
        put_op(
            NS_SESS,
            sess_key(session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?,
    ];
    commit_batch(host, ops).await?;
    Ok((true, !meta_v.value.paused && !rt_v.value.paused))
}

async fn recover_posted_orphan<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<crate::models::RoomMeta>,
    rt_v: &mut store::Versioned<SessionRuntime>,
    active: &ActiveTurn,
    ctx: NoticeCtx<'_>,
) -> Result<(bool, bool), HostError> {
    let session_id = ctx.0;
    let mut turn_inputs = Vec::new();
    for d in &mut rt_v.value.open_deliveries {
        if d.state == DeliveryState::Taken && d.turn.as_deref() == Some(active.turn_id.as_str()) {
            d.state = DeliveryState::Read;
            turn_inputs.push(d.clone());
        }
    }
    let turn_posts = load_turn_posts(host, &meta_v.value.id, Some(active)).await?;
    reconcile_posted_owed(
        &mut rt_v.value.replies_owed,
        &turn_inputs,
        &turn_posts,
        &active.ended_posts,
        session_id,
    );
    let has_pending = has_pending_wake(&rt_v.value);
    let holds = resp::list_holds(host, session_id).await?;
    let needs_notice = active.ended_posts.is_empty()
        && (!rt_v.value.replies_owed.is_empty() || has_pending || !holds.is_empty());
    let mut ops = Vec::new();
    if needs_notice {
        append_restart_notice(host, meta_v, &mut rt_v.value, ctx).await?;
        ops.push(put_op(
            NS_META,
            room_key(&meta_v.value.id),
            &meta_v.value,
            Some(meta_v.version),
        )?);
    }
    rt_v.value.last_activity_ms = host.now_ms();
    ops.push(put_op(
        NS_SESS,
        sess_key(session_id),
        &rt_v.value,
        Some(rt_v.version),
    )?);
    commit_batch(host, ops).await?;
    let should_wake = !meta_v.value.paused && !rt_v.value.paused && (needs_notice || has_pending);
    Ok((true, should_wake))
}

fn reconcile_posted_owed(
    replies_owed: &mut Vec<ReplyChannel>,
    turn_inputs: &[Delivery],
    turn_posts: &[PostEvent],
    ended_posts: &[String],
    session_id: &str,
) {
    if !ended_posts.is_empty() {
        replies_owed.clear();
        return;
    }
    let posts = posts_for_replies(turn_inputs, turn_posts, session_id);
    replies_owed.retain(|owed| {
        let Some(target) = &owed.target else {
            return false;
        };
        !turn_posts.iter().any(|event| {
            event.from.session_id() == Some(session_id)
                && event.post.home == owed.home
                && ((*target == Principal::Owner && event.post.mentions.is_empty())
                    || event.post.mentions.contains(target))
        })
    });
    for reply in final_replies(turn_inputs, &posts, ended_posts) {
        if !reply.posted.is_empty() {
            continue;
        }
        let already = replies_owed
            .iter()
            .any(|o| o.target == reply.reply.target && o.home == reply.reply.home);
        if !already {
            replies_owed.push(reply.reply);
        }
    }
}

async fn append_restart_notice<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<crate::models::RoomMeta>,
    rt: &mut SessionRuntime,
    ctx: NoticeCtx<'_>,
) -> Result<(), HostError> {
    let (session_id, event_id, notice_seq) = ctx;
    let seq = if let Some(existing) = *notice_seq {
        meta_v.value.feed_seq = meta_v.value.feed_seq.max(existing);
        existing
    } else {
        let entry = FeedEntry {
            id: event_id.to_owned(),
            seq: meta_v.value.feed_seq + 1,
            from: Principal::Engine,
            surface: Surface::Engine,
            post: PostCreated {
                text: RESTART_NOTICE_TEXT.to_owned(),
                home: Conversation::Feed,
                mentions: vec![Principal::session(session_id)],
                context: String::new(),
                spoken: false,
                source: None,
                hook: String::new(),
            },
            created_at_ms: host.now_ms(),
        };
        let room_id = meta_v.value.id.clone();
        let seq = store::append_feed_reconciling(host, &room_id, meta_v, &entry).await?;
        *notice_seq = Some(seq);
        seq
    };
    rt.open_deliveries.push(Delivery {
        seq,
        to: Principal::session(session_id),
        surface: Surface::Engine,
        reply: ReplyChannel::none(),
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
    });
    Ok(())
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(TICK_TIMER_ID.to_owned()),
        delay_ms: TICK_INTERVAL_MS,
        topic: TOPIC_ROOMS_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_tick<H: Host + ?Sized>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) async fn on_tick<H: Host + ?Sized>(_state: &RoomsState, host: &H) {
    let _ = reconcile_pending_wakes(host).await;
    schedule_tick(host).await;
}

async fn reconcile_pending_wakes<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let rooms = get_room_ids(host).await?.value;
    for room_id in rooms {
        let Some(meta_v) = get_meta(host, &room_id).await? else {
            continue;
        };
        if meta_v.value.paused {
            continue;
        }
        let Some(tree_v) = get_tree(host, &room_id).await? else {
            continue;
        };
        for sess in tree_v.value.sessions.values() {
            if sess.state == SessionState::Closed || sess.has_handler() {
                continue;
            }
            let rt = get_sess(host, &sess.id).await?.value;
            if rt.paused {
                continue;
            }
            let parked = rt.active_turn.as_ref().is_some_and(|t| t.parked);
            if parked || (rt.active_turn.is_none() && has_pending_wake(&rt)) {
                let _ = host.spawn_wake(room_id.clone(), sess.id.clone());
            }
        }
    }
    Ok(())
}

fn default_model_config() -> ModelConfig {
    ModelConfig {
        provider: "mock".to_owned(),
        model: "default".to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
    }
}
