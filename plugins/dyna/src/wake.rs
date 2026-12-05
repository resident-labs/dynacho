use dyna_room::batch::batch_deadline_ms;
use dyna_room::deliver::{final_replies, posts_for_replies};
use dyna_room::render::render_turn_ended;
use dyna_room::settle::{NoticeKind, SettleInput, SettleOutput, settle_turn};
use dyna_room::types::{
    Conversation, Delivery, DeliveryState, PostCreated, PostEvent, Principal, ReplyChannel,
    SessionId, SessionState, Surface, TurnCause, TurnOutcome,
};
use nacho_contracts::agent::{LoopPhase, ResumeReq, TurnRes};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::claim::{Claim, ClaimedInputs, claim_pending_steers, turn_still_claimed};
use crate::fold::{Session, load_session, standing};
use crate::host::{Host, HostError, call_void};
use crate::manifest::{
    ID, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_ROOMS_BATCH, TOPIC_ROOMS_TICK, TOPIC_SESSION_STEP,
    TOPIC_SESSION_TURN_SETTLED,
};
use crate::models::{
    ActiveTurn, EntryDelivery, FeedEntry, RoomTree, SessionRecord, SessionRuntime, SteerItem,
};
use crate::replies::{FinalReplyBatch, deliver_end_posts, deliver_turn_replies};
use crate::resp;
use crate::store::{
    self, NS_INDEX, NS_SESS, del_kv, generate_id, get_kv, get_meta, get_room_ids,
    get_tree_for_room, put_kv, room_key, sess_key,
};
use crate::turn_handoff::{WakeAction, execute_resume_turn, prepare_turn};
use crate::turn_settlement::{self, PendingSettlement};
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

enum SliceStop {
    Continue,
    Park,
    Closed,
}

enum ClaimedWake {
    Run(WakeAction),
    Reconcile(ActiveTurn),
}

pub(crate) async fn wake_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let _executor = state.gate(&executor_key(session_id)).hold_owned().await;
    let Some(work) = claim_turn(state, host, room_id, session_id).await? else {
        return Ok(());
    };
    let action = match work {
        ClaimedWake::Run(action) => action,
        ClaimedWake::Reconcile(active) => {
            reconcile_active(state, host, room_id, session_id, active).await?;
            return Ok(());
        }
    };
    run_claimed_turn(state, host, (room_id, session_id), action).await
}

fn executor_key(session_id: &str) -> String {
    format!("wake_executor/{session_id}")
}

struct ClaimCheck<'a> {
    ids: (&'a str, &'a str),
    turn_id: &'a str,
    resumed: bool,
}

async fn gate_claim<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    claim: &ClaimCheck<'_>,
    direct_steers: &mut Vec<SteerItem>,
) -> Result<bool, HostError> {
    match turn_still_claimed(state, host, claim.ids, claim.turn_id).await {
        Ok(claimed) => Ok(claimed),
        Err(error) if claim.resumed => Err(error),
        Err(error) => {
            let mut pending = PendingSettlement::failed(error.message);
            pending.input_recorded = false;
            pending.deferred_pre_dispatch = true;
            pending.retry_steers = std::mem::take(direct_steers);
            turn_settlement::settle(
                state,
                host,
                (claim.ids.0, claim.ids.1, claim.turn_id),
                pending,
            )
            .await?;
            Ok(false)
        }
    }
}

async fn run_claimed_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    mut action: WakeAction,
) -> Result<(), HostError> {
    crate::runtime_route::rebind_session_in_room(state, host, room_id, session_id).await;
    let (WakeAction::Start { turn_id, .. } | WakeAction::Resume { turn_id, .. }) = &action;
    let turn_id = turn_id.clone();
    let resumed = matches!(&action, WakeAction::Resume { .. });
    let mut direct_steers = match &mut action {
        WakeAction::Start { direct_steers, .. } => std::mem::take(direct_steers),
        WakeAction::Resume { .. } => Vec::new(),
    };
    let has_box = match crate::workspace::ensure_workspace_ready(state, host, room_id, session_id)
        .await
    {
        Ok(has_box) => has_box,
        Err(error) => {
            let mut pending = PendingSettlement::failed(error.message);
            pending.input_recorded = resumed;
            pending.deferred_pre_dispatch = !resumed;
            return turn_settlement::settle(state, host, (room_id, session_id, &turn_id), pending)
                .await;
        }
    };
    let ids = (room_id, session_id);
    let claim = ClaimCheck {
        ids,
        turn_id: &turn_id,
        resumed,
    };
    if !gate_claim(state, host, &claim, &mut direct_steers).await? {
        return Ok(());
    }
    let prepared = prepare_turn(host, session_id, action, has_box).await;
    if !gate_claim(state, host, &claim, &mut direct_steers).await? {
        return Ok(());
    }
    let step_budget = prepared.step_budget;
    let deferred_pre_dispatch = prepared.deferred_pre_dispatch;
    let initial = prepared.run(host, session_id).await;
    let input_recorded = resumed || initial.is_ok();
    let Some(mut pending) =
        drive_turn_slices(state, host, ids, (&turn_id, step_budget), initial).await?
    else {
        return Ok(());
    };
    pending.input_recorded = input_recorded;
    pending.deferred_pre_dispatch = deferred_pre_dispatch;
    if deferred_pre_dispatch {
        pending.retry_steers = direct_steers;
    }
    turn_settlement::settle(state, host, (room_id, session_id, &turn_id), pending).await
}

async fn drive_turn_slices<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    turn_meta: (&str, Option<u32>),
    mut slice_res: Result<TurnRes, HostError>,
) -> Result<Option<PendingSettlement>, HostError> {
    let (room_id, session_id) = ids;
    let (turn_id, step_budget) = turn_meta;
    loop {
        let turn = match slice_res {
            Ok(turn) => turn,
            Err(err) => return Ok(Some(PendingSettlement::failed(err.message))),
        };
        if step_budget.is_some() {
            emit_session_step(host, room_id, session_id, turn_id, &turn).await;
        }
        match turn.phase {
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
            phase => return turn_settlement::terminal(state, host, ids, turn.turn_id, phase).await,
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
) -> Result<Option<ClaimedWake>, HostError> {
    let turn_id = generate_id("turn")?;
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(None);
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return Ok(None);
    };
    if sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(None);
    }
    let step_budget = sess.step_budget.filter(|&n| n > 0);
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if let Some(active) = &rt.value.active_turn
        && (!active.parked || active.settlement.is_some())
    {
        return Ok(Some(ClaimedWake::Reconcile(active.clone())));
    }
    if meta.paused || rt.value.paused {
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
        rt,
    )
    .await
    .map(|action| action.map(ClaimedWake::Run))
}

async fn try_unpark_turn<H: Host + ?Sized>(
    host: &H,
    rt: &mut Session,
    step_budget: Option<u32>,
) -> Result<Option<ClaimedWake>, HostError> {
    let Some(active) = rt.value.active_turn.as_mut() else {
        return Ok(None);
    };
    let action = ClaimedWake::Run(WakeAction::Resume {
        turn_id: active.turn_id.clone(),
        step_budget,
    });
    active.parked = false;
    rt.save(host).await?;
    Ok(Some(action))
}

async fn claim_fresh_turn<H: Host + ?Sized>(
    host: &H,
    tree: &RoomTree,
    ids: (&str, &str, &str),
    step_budget: Option<u32>,
    mut rt: Session,
) -> Result<Option<WakeAction>, HostError> {
    let (room_id, session_id, turn_id) = ids;
    let claim = Claim {
        room_id,
        viewer: session_id,
        tree,
        turn_id,
        steered: false,
    };
    let direct_steers = rt.value.queued_steers.clone();
    let ClaimedInputs { items, posts } =
        claim_pending_steers(host, &mut rt.value, &claim).await?;
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: host.now_ms(),
        start_feed_seq: rt.value.watermark,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(host).await?;
    drop(rt);
    let activity = crate::activity::wake_text(&posts, direct_steers.len());
    let anchor_seq = crate::activity::append(host, session_id, activity).await;
    let (prompt, spans, images, attachments) =
        crate::input_provenance::collect_turn_items(items);
    let provenance = anchor_seq
        .filter(|_| !spans.is_empty())
        .map(|after_seq| crate::input_provenance::InitialProvenance { after_seq, spans });
    Ok(Some(WakeAction::Start {
        turn_id: turn_id.to_owned(),
        prompt,
        direct_steers,
        images,
        attachments,
        step_budget,
        provenance,
    }))
}

pub(crate) async fn settle_active_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SettleRequest,
) -> Result<SettleOutput, HostError> {
    let (outcome, continuation_committed) = if req.outcome == TurnOutcome::Failed
        && let Some(commit) = crate::account_switch::settle_failed_switch(state, host, &req).await?
    {
        (commit, true)
    } else {
        let Some(commit) = commit_settle(state, host, &req).await? else {
            return Ok(SettleOutput {
                replies: Vec::new(),
                next_owed: Vec::new(),
                waiting_notice: None,
                wait: None,
            });
        };
        (commit, false)
    };
    if let Some(text) = outcome.out.wait.as_ref().and_then(crate::activity::wait_text) {
        crate::activity::append(host, &req.session_id, text).await;
    }
    if let Some(parent_id) = outcome.parent.as_deref() {
        let _ = resp::progress_child(host, parent_id, &req.session_id).await;
    }
    emit_turn_settled(host, &req, continuation_committed).await;
    if !outcome.paused {
        for target in outcome.targets {
            host.spawn_wake(req.room_id.clone(), target);
        }
    }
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
) -> Result<Option<SettleCommit>, HostError> {
    let meta = get_meta(host, &req.room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room not found"))?;
    let tree = get_tree_for_room(host, &meta)
        .await?
        .ok_or_else(|| HostError::new("not_found", "room tree not found"))?;
    let mut rt = load_session(state, host, &req.room_id, &req.session_id).await?;
    let Some(active) = rt
        .value
        .active_turn
        .take()
        .filter(|active| active.turn_id == req.turn_id)
    else {
        return Ok(None);
    };
    crate::account_switch::settle_continuation(host, &mut rt.value, req).await;
    let settle_meta = settle_meta(&tree, req);
    let settle_in = build_settle_input(host, &tree, &rt.value, Some(&active), &settle_meta).await?;
    let out = settle_turn(&mut rt.value.open_deliveries, &settle_in);
    if req.cause == TurnCause::InputUnsent {
        requeue_session_input(&mut rt.value, req);
    }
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
        after_seq: active.start_feed_seq,
    };
    let mut targets = deliver_turn_replies(host, &batch).await?;
    if !rt.value.paused && has_pending_wake(&rt.value) {
        targets.push(req.session_id.clone());
    }
    rt.save(host).await?;
    drop(rt);
    let targets = finish_reply_targets(state, host, &batch, targets).await?;
    let parent = tree
        .sessions
        .get(&req.session_id)
        .and_then(|s| s.parent.clone());
    Ok(Some(SettleCommit {
        out,
        paused: meta.paused,
        targets,
        parent,
    }))
}

fn requeue_session_input(rt: &mut SessionRuntime, req: &SettleRequest) {
    for d in rt.open_deliveries.iter_mut().filter(|d| {
        d.to.session_id() == Some(req.session_id.as_str())
            && d.turn.as_deref() == Some(req.turn_id.as_str())
            && d.surface == Surface::Session
            && matches!(d.state, DeliveryState::Taken | DeliveryState::Read)
    }) {
        d.state = DeliveryState::Pending;
        d.turn = None;
        d.wake = false;
        d.steered = false;
    }
}

async fn finish_reply_targets<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    batch: &FinalReplyBatch<'_>,
    mut targets: Vec<SessionId>,
) -> Result<Vec<SessionId>, HostError> {
    for target in deliver_end_posts(state, host, batch).await? {
        if !targets.iter().any(|s| s == &target) {
            targets.push(target);
        }
    }
    targets.retain(|id| {
        !batch
            .tree
            .sessions
            .get(id)
            .is_some_and(SessionRecord::has_handler)
    });
    Ok(targets)
}

async fn emit_turn_settled<H: Host + ?Sized>(
    host: &H,
    req: &SettleRequest,
    continuation_committed: bool,
) {
    crate::redraw::emit_ui_updated(host, "turn_settled").await;
    let mut event = json!({
        "room_id": req.room_id,
        "session_id": req.session_id,
        "turn_id": req.turn_id,
        "outcome": req.outcome,
        "final_text": req.final_text,
        "error": req.error,
        "usage": json!({}),
    });
    if continuation_committed {
        event["continuation_committed"] = json!(true);
    }
    let _ = host.emit(TOPIC_SESSION_TURN_SETTLED, event).await;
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
        turn_posts,
        ended_posts,
        current_wait: waits.get(&meta.req.session_id).cloned(),
        child_at_work,
        previous_owed: rt.replies_owed.clone(),
    })
}

const INTERRUPTED_OUTCOME: &str = "Turn interrupted. Its outcome could not be confirmed. The original input was not submitted again.";
const RESTART_NOTICE_TEXT: &str = "Your previous turn was interrupted. Its outcome could not be confirmed. The original input was not submitted again. Continue your open work until done or blocked.";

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
    let Some(_executor) = state.gate(&executor_key(&sess.id)).try_hold_owned() else {
        return Ok(false);
    };
    let rt = load_session(state, host, room_id, &sess.id).await?.value;
    if let Some(active) = rt.active_turn {
        if active.parked && active.settlement.is_none() {
            if !room_paused && !rt.paused {
                host.spawn_wake(room_id.to_owned(), sess.id.clone());
            }
            return Ok(false);
        }
        return reconcile_active(state, host, room_id, &sess.id, active).await;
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
        && (rt.active_turn.is_some()
            || !rt.open_deliveries.is_empty()
            || !rt.replies_owed.is_empty())
    {
        rt.active_turn = None;
        rt.open_deliveries.clear();
        rt.replies_owed.clear();
        put_kv(host, NS_SESS, &sess_key(session_id), &rt).await?;
    }
    resp::discard_job_holds(host, session_id).await?;
    drop(held);
    state.drop_gate(&sess_key(session_id));
    state.drop_gate(&executor_key(session_id));
    let _ = crate::account_switch::clear_fresh(host, session_id).await;
    Ok(())
}

struct Orphan<'a> {
    room_id: &'a str,
    session_id: &'a str,
    room_paused: bool,
    active: &'a ActiveTurn,
}

async fn reconcile_active<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    active: ActiveTurn,
) -> Result<bool, HostError> {
    let ids = (room_id, session_id, active.turn_id.as_str());
    if let Some(pending) = active.settlement {
        turn_settlement::finish(state, host, ids, pending).await?;
        return Ok(true);
    }
    if let Some(pending) = turn_settlement::recover(state, host, ids).await? {
        turn_settlement::settle(state, host, ids, pending).await?;
        return Ok(true);
    }
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(false);
    };
    let mut rt = load_session(state, host, room_id, session_id).await?;
    if rt
        .value
        .active_turn
        .as_ref()
        .is_none_or(|turn| turn.turn_id != active.turn_id)
    {
        return Ok(false);
    }
    rt.value.active_turn = None;
    let orphan = Orphan {
        room_id,
        session_id,
        room_paused: meta.paused,
        active: &active,
    };
    let posts = load_turn_posts(host, room_id, session_id, Some(&active)).await?;
    let (recovered, should_wake) = recover_posted_orphan(host, &mut rt, &orphan, posts).await?;
    drop(rt);
    emit_turn_settled(
        host,
        &SettleRequest {
            room_id: room_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: active.turn_id,
            outcome: TurnOutcome::Failed,
            cause: TurnCause::None,
            final_text: String::new(),
            error: INTERRUPTED_OUTCOME.to_owned(),
        },
        false,
    )
    .await;
    if should_wake {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
    }
    Ok(recovered)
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
    let needs_notice = ended_posts.is_empty()
        && (turn_posts.is_empty() || !rt.value.replies_owed.is_empty() || has_pending);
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
        let Some(tree) = store::get_tree_for_wake_reconciliation(host, &meta).await? else {
            continue;
        };
        for sess in tree.sessions.values() {
            reconcile_session_wake(state, host, (&room_id, meta.paused), &tree, sess).await?;
        }
    }
    Ok(())
}

async fn reconcile_session_wake<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, room_paused): (&str, bool),
    tree: &RoomTree,
    sess: &SessionRecord,
) -> Result<(), HostError> {
    if sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(());
    }
    let Some(_executor) = state.gate(&executor_key(&sess.id)).try_hold_owned() else {
        return Ok(());
    };
    let session = load_session(state, host, room_id, &sess.id).await?;
    let rt = &session.value;
    if let Some(active) = &rt.active_turn {
        if !active.parked || active.settlement.is_some() || (!room_paused && !rt.paused) {
            host.spawn_wake(room_id.to_owned(), sess.id.clone());
        }
        return Ok(());
    }
    if room_paused || rt.paused {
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
