use std::collections::HashSet;

use dyna_room::batch::batch_deadline_ms;
use dyna_room::deliver::{final_replies, posts_for_replies};
use dyna_room::render::render_turn_ended;
use dyna_room::settle::{NoticeKind, SettleInput, SettleOutput, settle_turn};
use dyna_room::types::{
    AttachmentRef, Conversation, Delivery, DeliveryState, PostCreated, PostEvent, Principal,
    ReplyChannel, SessionId, SessionState, Surface, TurnCause, TurnOutcome,
};
use nacho_contracts::agent::{LoopPhase, ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::claim::{Claim, claim_pending_steers};
use crate::fold::{Session, load_session, standing};
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{
    ID, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_ROOMS_BATCH, TOPIC_ROOMS_TICK, TOPIC_SESSION_STEP,
    TOPIC_SESSION_TURN_SETTLED,
};
use crate::models::{
    ActiveTurn, EntryDelivery, FeedEntry, RoomTree, SessionRecord, SessionRuntime,
};
use crate::profile;
use crate::replies::{FinalReplyBatch, deliver_end_posts, deliver_turn_replies};
use crate::resp;
use crate::stopped;
use crate::store::{
    self, NS_INDEX, NS_SESS, del_kv, generate_id, get_kv, get_meta, get_room_ids, get_tree_for_room,
    put_kv, room_key, sess_key,
};
pub(crate) use crate::waiting::compute_waits;
use crate::waiting::{find_child_at_work, has_pending_wake, wake_stranded_owed};

pub(crate) struct SettleRequest {
    pub room_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub outcome: TurnOutcome,
    pub cause: TurnCause,
    pub final_text: String,
    pub error: String,
}

enum WakeAction {
    Start {
        turn_id: String,
        prompt: String,
        images: Vec<ImageAttachment>,
        attachments: Vec<AttachmentRef>,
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
    let Some(action) = claim_turn(state, host, room_id, session_id).await? else {
        return Ok(());
    };
    crate::runtime_route::rebind_session_in_room(state, host, room_id, session_id).await;
    let (WakeAction::Start { turn_id, .. } | WakeAction::Resume { turn_id, .. }) = &action;
    if !crate::workspace::prepare_or_fail(state, host, (room_id, session_id, turn_id)).await? {
        return Ok(());
    }
    let (turn_id, step_budget, initial) = run_initial_slice(host, session_id, action).await;
    let ids = (room_id, session_id);
    let settled = drive_turn_slices(state, host, ids, (&turn_id, step_budget), initial).await?;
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
    host: &H,
    session_id: &str,
    action: WakeAction,
) -> (String, Option<u32>, Result<TurnRes, HostError>) {
    match action {
        WakeAction::Start {
            turn_id,
            prompt,
            images,
            attachments,
            step_budget,
        } => {
            let res = match profile::turn_model(host, session_id).await {
                Ok(model) => {
                    let req = RunTurnReq {
                        session_id: session_id.to_owned(),
                        prompt,
                        images,
                        attachments,
                        model_config: model.model_config,
                        max_steps: dyna_session_contracts::UNBOUNDED_TURN_MAX_STEPS,
                        step_budget,
                        supports_vision: model.supports_vision,
                        context_window: model.context_window,
                    };
                    execute_run_turn(host, &req).await
                }
                Err(err) => Err(err),
            };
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
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    turn_meta: (&str, Option<u32>),
    mut slice_res: Result<TurnRes, HostError>,
) -> Result<Option<(TurnOutcome, String, String)>, HostError> {
    let (room_id, session_id) = ids;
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
                let ended = stopped::completed(state, host, ids, turn.turn_id, answer).await;
                return Ok(Some(ended));
            }
            LoopPhase::Failed { error } => {
                return Ok(Some((TurnOutcome::Failed, String::new(), error)));
            }
            LoopPhase::PendingModel | LoopPhase::PendingExec { .. } => {
                match check_slice_stop(host, room_id, session_id).await? {
                    SliceStop::Closed => return Ok(None),
                    SliceStop::Park => {
                        park_active_turn(state, host, ids, turn_id, turn.step).await?;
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
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(SliceStop::Closed);
    };
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(SliceStop::Closed);
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return Ok(SliceStop::Closed);
    };
    if sess.state == SessionState::Closed {
        return Ok(SliceStop::Closed);
    }
    if meta.paused || standing(host, session_id).await?.paused {
        return Ok(SliceStop::Park);
    }
    Ok(SliceStop::Continue)
}

async fn park_active_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    turn_id: &str,
    steps_completed: u32,
) -> Result<(), HostError> {
    let (room_id, session_id) = ids;
    let mut rt = load_session(state, host, room_id, session_id).await?;
    let Some(active) = rt.value.active_turn.as_mut() else {
        return Ok(());
    };
    if active.turn_id != turn_id {
        return Ok(());
    }
    active.parked = true;
    active.steps_completed = steps_completed;
    rt.save(host).await
}

async fn claim_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<WakeAction>, HostError> {
    let turn_id = generate_id("turn")?;
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(None);
    };
    if meta.paused {
        return Ok(None);
    }
    let Some(sess) = tree.sessions.get(session_id) else {
        return Ok(None);
    };
    if sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(None);
    }
    let step_budget = sess.step_budget.filter(|&n| n > 0);
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if rt.value.paused {
        return Ok(None);
    }
    if rt.value.active_turn.is_some() {
        return try_unpark_turn(host, &mut rt, step_budget).await;
    }
    if !has_pending_wake(&rt.value) {
        return Ok(None);
    }
    if let Some(deadline) = pending_batch_deadline(&rt.value, host.now_ms()) {
        drop(rt);
        schedule_batch_wake(host, room_id, session_id, deadline).await;
        return Ok(None);
    }
    claim_fresh_turn(
        host,
        &tree,
        (room_id, session_id, &turn_id),
        step_budget,
        &mut rt,
    )
    .await
}

async fn try_unpark_turn<H: Host + ?Sized>(
    host: &H,
    rt: &mut Session,
    step_budget: Option<u32>,
) -> Result<Option<WakeAction>, HostError> {
    let Some(active) = rt.value.active_turn.as_mut() else {
        return Ok(None);
    };
    if !active.parked {
        return Ok(None);
    }
    let resumed_id = active.turn_id.clone();
    active.parked = false;
    rt.save(host).await?;
    Ok(Some(WakeAction::Resume {
        turn_id: resumed_id,
        step_budget,
    }))
}

async fn claim_fresh_turn<H: Host + ?Sized>(
    host: &H,
    tree: &RoomTree,
    ids: (&str, &str, &str),
    step_budget: Option<u32>,
    rt: &mut Session,
) -> Result<Option<WakeAction>, HostError> {
    let (room_id, session_id, turn_id) = ids;
    let claim = Claim {
        room_id,
        viewer: session_id,
        tree,
        turn_id,
        steered: false,
    };
    let items = claim_pending_steers(host, &mut rt.value, &claim).await?;
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: host.now_ms(),
        start_feed_seq: rt.value.watermark,
        parked: false,
        steps_completed: 0,
    });
    rt.save(host).await?;
    let mut prompts = Vec::with_capacity(items.len());
    let mut images = Vec::new();
    let mut attachments = Vec::new();
    for item in items {
        prompts.push(item.prompt);
        images.extend(item.images);
        attachments.extend(item.attachments);
    }
    Ok(Some(WakeAction::Start {
        turn_id: turn_id.to_owned(),
        prompt: prompts.join("\n\n"),
        images,
        attachments,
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
    state: &RoomsState,
    host: &H,
    mut req: SettleRequest,
) -> Result<SettleOutput, HostError> {
    let switch = if req.outcome == TurnOutcome::Failed {
        crate::account_switch::commit_switch(state, host, &req).await
    } else {
        Ok(None)
    };
    let outcome = match switch {
        Ok(Some(mut commit)) => {
            if let Err(err) = crate::account_switch::clear_fresh(host, &req.session_id).await {
                req.error = format!(
                    "Conversation reset, but could not finish the account switch: {}",
                    err.message
                );
                commit.targets.clear();
                let event = AppendEventReq {
                    session_id: req.session_id.clone(),
                    kind: "error".to_owned(),
                    payload: json!({"role": "system", "content": req.error}),
                };
                let _ = call_void(host, services::SESSION, "append_event", &event).await;
            }
            commit
        }
        Ok(None) => commit_settle(state, host, &req).await?,
        Err(err) => {
            let _ = crate::account_switch::clear_fresh(host, &req.session_id).await;
            req.error = format!("Could not switch accounts: {}", err.message);
            let mut commit = commit_settle(state, host, &req).await?;
            commit.targets.retain(|target| target != &req.session_id);
            commit
        }
    };
    if !outcome.paused {
        for target in outcome.targets {
            host.spawn_wake(req.room_id.clone(), target);
        }
    }
    if let Some(parent_id) = outcome.parent.as_deref() {
        let _ = resp::progress_child(host, parent_id, &req.session_id).await;
    }
    emit_turn_settled(host, &req).await;
    Ok(outcome.out)
}

pub(crate) struct SettleCommit {
    pub out: SettleOutput,
    pub paused: bool,
    pub targets: Vec<SessionId>,
    pub parent: Option<SessionId>,
}

async fn commit_settle<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &SettleRequest,
) -> Result<SettleCommit, HostError> {
    let meta = get_meta(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room not found"))?;
    let tree = get_tree_for_room(host, &meta)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    let mut rt = load_session(state, host, &req.room_id, &req.session_id).await?;
    let active = rt.value.active_turn.take();
    let settle_meta = settle_meta(&tree, req);
    let settle_in =
        build_settle_input(host, &tree, &rt.value, active.as_ref(), &settle_meta).await?;
    let out = settle_turn(&mut rt.value.open_deliveries, &settle_in);
    rt.value.replies_owed = out.next_owed.clone();
    let now = host.now_ms();
    rt.value.last_activity_ms = now;
    rt.value.last_turn_ended_ms = now;
    rt.value.last_turn_ended_seq = rt.value.watermark;
    let reply_text = render_turn_ended(req.outcome, &req.final_text, &req.error);
    let batch = FinalReplyBatch {
        room_id: &req.room_id,
        from_session: &req.session_id,
        tree: &tree,
        replies: &out.replies,
        ended_posts: &settle_in.ended_posts,
        text: &reply_text,
        waiting_notice: out.waiting_notice.as_deref(),
        reply_seed: &req.turn_id,
        after_seq: active.as_ref().map_or(0, |a| a.start_feed_seq),
    };
    let mut targets = deliver_turn_replies(host, &batch).await?;
    if !rt.value.paused && has_pending_wake(&rt.value) {
        targets.push(req.session_id.clone());
    }
    rt.save(host).await?;
    drop(rt);
    for target in deliver_end_posts(state, host, &batch).await? {
        if !targets.iter().any(|s| s == &target) {
            targets.push(target);
        }
    }
    targets.retain(|id| {
        !tree
            .sessions
            .get(id)
            .is_some_and(SessionRecord::has_handler)
    });
    let parent = tree
        .sessions
        .get(&req.session_id)
        .and_then(|s| s.parent.clone());
    Ok(SettleCommit {
        out,
        paused: meta.paused,
        targets,
        parent,
    })
}

async fn emit_turn_settled<H: Host + ?Sized>(host: &H, req: &SettleRequest) {
    crate::redraw::emit_ui_updated(host, "turn_settled").await;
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

pub(crate) async fn build_switch_settle_input<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    rt: &SessionRuntime,
    active: Option<&ActiveTurn>,
    req: &SettleRequest,
) -> Result<SettleInput, HostError> {
    let meta = settle_meta(room_tree, req);
    let mut input = build_settle_input(host, room_tree, rt, active, &meta).await?;
    input.deferred_retry = true;
    Ok(input)
}

struct SettleMeta<'a> {
    req: &'a SettleRequest,
    sess_name: String,
    no_reply_posts: bool,
}

async fn load_turn_posts<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    active: Option<&ActiveTurn>,
) -> Result<(Vec<PostEvent>, Vec<String>), HostError> {
    let Some(active) = active else {
        return Ok((Vec::new(), Vec::new()));
    };
    let entries = store::read_feed(host, room_id, active.start_feed_seq, None).await?;
    let mut posts = Vec::new();
    let mut ended = Vec::new();
    for entry in entries.into_iter().filter(|e| {
        e.from.session_id() == Some(session_id)
            && !matches!(e.surface, Surface::Session | Surface::Engine)
    }) {
        if entry.end_turn {
            ended.push(entry.id.clone());
        }
        posts.push(PostEvent {
            id: entry.id,
            seq: entry.seq,
            from: entry.from,
            post: entry.post,
        });
    }
    Ok((posts, ended))
}

async fn build_settle_input<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    rt: &SessionRuntime,
    active: Option<&ActiveTurn>,
    meta: &SettleMeta<'_>,
) -> Result<SettleInput, HostError> {
    let (turn_posts, ended_posts) =
        load_turn_posts(host, &meta.req.room_id, &meta.req.session_id, active).await?;
    let waits = compute_waits(host, room_tree).await?;
    let child_at_work =
        find_child_at_work(host, &meta.req.room_id, room_tree, &meta.req.session_id).await?;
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
        ended_posts,
        current_wait: waits.get(&meta.req.session_id).cloned(),
        child_at_work,
        previous_owed: rt.replies_owed.clone(),
    })
}

const RESTART_NOTICE_TEXT: &str = "The host restarted and interrupted your previous turn. Continue your open work until done or blocked.";

pub(crate) async fn reconcile_startup<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<usize, HostError> {
    migrate_legacy_room_index(host).await?;
    crate::session_meta::migrate_parents(host).await?;
    crate::session_meta::migrate_room_folders(host).await?;
    let mut recovered_count = 0usize;
    for room_id in get_room_ids(host).await? {
        let Some(meta) = get_meta(host, &room_id).await? else {
            continue;
        };
        let Some(tree) = store::get_tree_for_wake_reconciliation(host, &meta).await? else {
            continue;
        };
        for sess in tree.sessions.values() {
            if reconcile_session(state, host, &room_id, meta.paused, sess).await? {
                recovered_count += 1;
            }
        }
    }
    Ok(recovered_count)
}

async fn migrate_legacy_room_index<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    if let Some(legacy) = get_kv::<H, Vec<String>>(host, NS_INDEX, "rooms").await? {
        for id in legacy {
            put_kv(host, NS_INDEX, &room_key(&id), &id).await?;
        }
        del_kv(host, NS_INDEX, "rooms").await?;
    }
    Ok(())
}

async fn reconcile_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    room_paused: bool,
    sess: &SessionRecord,
) -> Result<bool, HostError> {
    if sess.state == SessionState::Closed {
        clear_closed_runtime(state, host, &sess.id).await?;
        return Ok(false);
    }
    if sess.has_handler() {
        return Ok(false);
    }
    let rt = load_session(state, host, room_id, &sess.id).await?.value;
    if let Some(active) = rt.active_turn {
        if active.parked {
            if !room_paused && !rt.paused {
                host.spawn_wake(room_id.to_owned(), sess.id.clone());
            }
            return Ok(false);
        }
        return recover_orphaned_turn(state, host, room_id, &sess.id).await;
    }
    if !room_paused && !rt.paused && has_pending_wake(&rt) {
        if let Some(deadline) = pending_batch_deadline(&rt, host.now_ms()) {
            schedule_batch_wake(host, room_id, &sess.id, deadline).await;
        } else {
            host.spawn_wake(room_id.to_owned(), sess.id.clone());
        }
    }
    Ok(false)
}

async fn clear_closed_runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let held = state.gate(&sess_key(session_id)).hold_owned().await;
    let found = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id)).await?;
    if let Some(mut rt) = found
        && (rt.active_turn.is_some() || !rt.open_deliveries.is_empty() || !rt.replies_owed.is_empty())
    {
        rt.active_turn = None;
        rt.open_deliveries.clear();
        rt.replies_owed.clear();
        put_kv(host, NS_SESS, &sess_key(session_id), &rt).await?;
    }
    resp::discard_job_holds(host, session_id).await?;
    drop(held);
    state.drop_gate(&sess_key(session_id));
    let _ = crate::account_switch::clear_fresh(host, session_id).await;
    Ok(())
}

struct Orphan<'a> {
    room_id: &'a str,
    session_id: &'a str,
    room_paused: bool,
    active: &'a ActiveTurn,
}

async fn recover_orphaned_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let (recovered, should_wake) = commit_recovery(state, host, room_id, session_id).await?;
    if should_wake {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
    }
    Ok(recovered)
}

async fn commit_recovery<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(bool, bool), HostError> {
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok((false, false));
    };
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if !rt.value.active_turn.as_ref().is_some_and(|a| !a.parked) {
        return Ok((false, false));
    }
    let Some(active) = rt.value.active_turn.take() else {
        return Ok((false, false));
    };
    let orphan = Orphan {
        room_id,
        session_id,
        room_paused: meta.paused,
        active: &active,
    };
    let (turn_posts, ended_posts) =
        load_turn_posts(host, room_id, session_id, Some(&active)).await?;
    if turn_posts.is_empty() {
        recover_unposted_orphan(host, &mut rt, &orphan).await
    } else {
        recover_posted_orphan(host, &mut rt, &orphan, (turn_posts, ended_posts)).await
    }
}

async fn recover_unposted_orphan<H: Host + ?Sized>(
    host: &H,
    rt: &mut Session,
    orphan: &Orphan<'_>,
) -> Result<(bool, bool), HostError> {
    for d in &mut rt.value.open_deliveries {
        if d.state == DeliveryState::Taken
            && d.turn.as_deref() == Some(orphan.active.turn_id.as_str())
        {
            d.state = DeliveryState::Pending;
            d.turn = None;
            d.wake = true;
        }
    }
    append_restart_notice(host, orphan).await?;
    rt.value.last_activity_ms = host.now_ms();
    rt.save(host).await?;
    Ok((true, !orphan.room_paused && !rt.value.paused))
}

async fn recover_posted_orphan<H: Host + ?Sized>(
    host: &H,
    rt: &mut Session,
    orphan: &Orphan<'_>,
    posts: (Vec<PostEvent>, Vec<String>),
) -> Result<(bool, bool), HostError> {
    let (turn_posts, ended_posts) = posts;
    let mut turn_inputs = Vec::new();
    for d in &mut rt.value.open_deliveries {
        if d.state == DeliveryState::Taken
            && d.turn.as_deref() == Some(orphan.active.turn_id.as_str())
        {
            d.state = DeliveryState::Read;
            turn_inputs.push(d.clone());
        }
    }
    reconcile_posted_owed(
        &mut rt.value.replies_owed,
        &turn_inputs,
        &turn_posts,
        &ended_posts,
        orphan.session_id,
    );
    let has_pending = has_pending_wake(&rt.value);
    let holds = resp::list_holds(host, orphan.session_id).await?;
    let needs_notice = ended_posts.is_empty()
        && (!rt.value.replies_owed.is_empty() || has_pending || !holds.is_empty());
    if needs_notice {
        append_restart_notice(host, orphan).await?;
    }
    rt.value.last_activity_ms = host.now_ms();
    rt.save(host).await?;
    let should_wake = !orphan.room_paused && !rt.value.paused && (needs_notice || has_pending);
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
    orphan: &Orphan<'_>,
) -> Result<(), HostError> {
    let id = format!("{}_restart", orphan.active.turn_id);
    let seen = store::read_feed(host, orphan.room_id, orphan.active.start_feed_seq, None)
        .await?
        .iter()
        .any(|e| e.id == id);
    if seen {
        return Ok(());
    }
    let entry = FeedEntry {
        id,
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: RESTART_NOTICE_TEXT.to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(orphan.session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::batched_wake(
            orphan.session_id,
            Surface::Engine,
            ReplyChannel::none(),
        )],
        end_turn: false,
        notice_kind: Some(NoticeKind::EngineRestarted),
        attachments: Vec::new(),
    };
    store::append_post(host, orphan.room_id, &entry).await?;
    Ok(())
}

pub(crate) async fn schedule_batch_wake<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    deadline_ms: i64,
) {
    let delay_ms = u64::try_from((deadline_ms - host.now_ms()).max(1)).unwrap_or(1);
    let req = ScheduleTimerReq {
        timer_id: Some(format!("dyna.rooms.batch.{session_id}")),
        delay_ms,
        topic: TOPIC_ROOMS_BATCH.to_owned(),
        payload: json!({ "room_id": room_id, "session_id": session_id }),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) fn on_batch_wake<H: Host + ?Sized>(host: &H, payload: Value) {
    let Some(room_id) = payload.get("room_id").and_then(Value::as_str) else {
        return;
    };
    let Some(session_id) = payload.get("session_id").and_then(Value::as_str) else {
        return;
    };
    if !room_id.is_empty() && !session_id.is_empty() {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
    }
}

fn pending_batch_deadline(rt: &SessionRuntime, now_ms: i64) -> Option<i64> {
    if !rt.queued_steers.is_empty() {
        return None;
    }
    batch_deadline_ms(
        rt.last_turn_ended_ms,
        rt.last_turn_ended_seq,
        now_ms,
        &rt.open_deliveries,
    )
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

pub(crate) async fn on_tick<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let _ = reconcile_pending_wakes(state, host).await;
    schedule_tick(host).await;
}

async fn reconcile_pending_wakes<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<(), HostError> {
    for room_id in get_room_ids(host).await? {
        let Some(meta) = get_meta(host, &room_id).await? else {
            continue;
        };
        if meta.paused {
            continue;
        }
        let Some(tree) = store::get_tree_for_wake_reconciliation(host, &meta).await? else {
            continue;
        };
        for sess in tree.sessions.values() {
            reconcile_session_wake(state, host, &room_id, &tree, sess).await?;
        }
    }
    Ok(())
}

async fn reconcile_session_wake<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    tree: &RoomTree,
    sess: &SessionRecord,
) -> Result<(), HostError> {
    if sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(());
    }
    let session = load_session(state, host, room_id, &sess.id).await?;
    let rt = &session.value;
    if rt.paused {
        return Ok(());
    }
    if rt.active_turn.as_ref().is_some_and(|t| t.parked) {
        host.spawn_wake(room_id.to_owned(), sess.id.clone());
        return Ok(());
    }
    if rt.active_turn.is_some() {
        return Ok(());
    }
    if has_pending_wake(rt) {
        if let Some(deadline) = pending_batch_deadline(rt, host.now_ms()) {
            schedule_batch_wake(host, room_id, &sess.id, deadline).await;
        } else {
            host.spawn_wake(room_id.to_owned(), sess.id.clone());
        }
    } else if !rt.replies_owed.is_empty()
        && wake_stranded_owed(host, room_id, tree, &sess.id).await?
    {
        host.spawn_wake(room_id.to_owned(), sess.id.clone());
    }
    Ok(())
}
