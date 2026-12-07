use std::collections::HashMap;

use dyna_room::input_provenance::InputOrigin;
use dyna_room::render::{frame_reply, input_frame_for_delivery, render_input_with_body_span};
use dyna_room::settle::{NoticeKind, mark_superseded_notices};
use dyna_room::types::{Delivery, DeliveryState, Principal, ReplyKind, SessionState};

use crate::activity::ClaimedPost;
use crate::api::RoomsState;
use crate::fold::{Session, load_session, load_stored_session};
use crate::host::{Host, HostError};
use crate::models::{ActiveTurn, ClaimedOrigin, FeedEntry, RoomTree, SessionRuntime, SteerItem};
use crate::profile::TurnModel;
use crate::resp;
use crate::store::{self, generate_id, get_meta, get_tree_for_room, room_key};
use crate::turn_handoff::WakeAction;
use crate::turn_settlement::{self, PendingSettlement};
use crate::waiting::has_pending_wake;
use crate::wake::{pending_batch_deadline, schedule_batch_wake};

pub(crate) async fn turn_still_claimed<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    turn_id: &str,
) -> Result<bool, HostError> {
    let (room_id, session_id) = ids;
    let Some(meta) = store::get_meta(host, room_id).await? else {
        return Ok(false);
    };
    let Some(tree) = store::get_tree_for_room(host, &meta).await? else {
        return Ok(false);
    };
    if tree
        .sessions
        .get(session_id)
        .is_none_or(|sess| sess.state == SessionState::Closed)
    {
        return Ok(false);
    }
    let rt = load_session(state, host, room_id, session_id).await?;
    Ok(rt
        .value
        .active_turn
        .as_ref()
        .is_some_and(|active| active.turn_id == turn_id))
}

pub(crate) struct Claim<'a> {
    pub room_id: &'a str,
    pub viewer: &'a str,
    pub tree: &'a RoomTree,
    pub turn_id: &'a str,
    pub steered: bool,
}

pub(crate) struct ClaimedInputs {
    pub items: Vec<SteerItem>,
    pub posts: Vec<ClaimedPost>,
    jobs: Vec<String>,
}

async fn release_pending_jobs<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    session: &mut Session,
) -> Result<(), HostError> {
    let pending = std::mem::take(&mut session.value.pending_job_releases);
    if pending.is_empty() {
        return Ok(());
    }
    let mut left = Vec::new();
    for job in pending {
        if resp::release_job_confirmed(host, session_id, &job)
            .await
            .is_err()
        {
            left.push(job);
        }
    }
    session.value.pending_job_releases = left;
    session.save(host).await
}

async fn release_pending_for<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) {
    let Ok(mut session) = load_session(state, host, room_id, session_id).await else {
        return;
    };
    let _ = release_pending_jobs(host, session_id, &mut session).await;
}

pub(crate) async fn drain_pending_releases<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<(), HostError> {
    for room_id in store::get_room_ids(host).await? {
        let Some(meta) = get_meta(host, &room_id).await? else {
            continue;
        };
        let Some(tree) = store::get_tree_for_wake_reconciliation(host, &meta).await? else {
            continue;
        };
        for sess in tree.sessions.values() {
            let Ok((mut session, _)) = load_stored_session(state, host, &sess.id).await else {
                continue;
            };
            let _ = release_pending_jobs(host, &sess.id, &mut session).await;
        }
    }
    Ok(())
}

pub(crate) async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
) -> Result<ClaimedInputs, HostError> {
    let inputs = prepare_pending_steers(host, rt, claim).await?;
    for job in &inputs.jobs {
        resp::release(host, claim.viewer, resp::KIND_JOB, job).await?;
    }
    Ok(inputs)
}

async fn prepare_pending_steers<H: Host + ?Sized>(
    host: &H,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
) -> Result<ClaimedInputs, HostError> {
    let mut jobs = Vec::new();
    let mut items: Vec<SteerItem> = std::mem::take(&mut rt.queued_steers);
    let mut posts = Vec::new();
    let claimable = |d: &Delivery| d.state == DeliveryState::Pending && (!claim.steered || d.wake);
    let min_seq = rt
        .open_deliveries
        .iter()
        .filter(|d| claimable(d))
        .map(|d| d.seq)
        .min();
    let Some(min_seq) = min_seq else {
        return Ok(ClaimedInputs { items, posts, jobs });
    };
    let feed = store::read_feed(host, claim.room_id, min_seq.saturating_sub(1), None).await?;
    let by_seq: HashMap<u64, &FeedEntry> = feed.iter().map(|e| (e.seq, e)).collect();
    let kinds: HashMap<u64, NoticeKind> = by_seq
        .iter()
        .filter_map(|(&seq, e)| e.notice_kind.clone().map(|k| (seq, k)))
        .collect();
    mark_superseded_notices(&mut rt.open_deliveries, claim.viewer, &kinds);
    for delivery in &mut rt.open_deliveries {
        if !claimable(delivery) {
            continue;
        }
        delivery.state = DeliveryState::Taken;
        delivery.turn = Some(claim.turn_id.to_owned());
        delivery.steered = claim.steered;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            if let Some(NoticeKind::JobCompletion(job)) = &entry.notice_kind {
                jobs.push(job.id.clone());
            }
            let mut frame = input_frame_for_delivery(claim.tree, claim.viewer, entry, delivery);
            if delivery.reply.kind == ReplyKind::None
                && let Some(owed) = rt.replies_owed.iter().find(|r| r.kind == ReplyKind::Final)
            {
                frame.reply = frame_reply(claim.tree, claim.viewer, owed);
            }
            let (prompt, body_start, body_end) = render_input_with_body_span(&frame, &entry.post);
            items.push(SteerItem {
                prompt,
                images: Vec::new(),
                attachments: crate::attachments::entry_attachments(entry).to_vec(),
                origin: Some(ClaimedOrigin {
                    origin: entry_origin(claim.tree, entry),
                    surface: delivery.surface,
                    body_start,
                    body_end,
                }),
            });
            posts.push(ClaimedPost {
                sender: frame.sender,
                surface: delivery.surface,
                wake: delivery.wake,
            });
        }
    }
    Ok(ClaimedInputs { items, posts, jobs })
}

fn entry_origin(tree: &RoomTree, entry: &FeedEntry) -> InputOrigin {
    if !entry.post.hook.is_empty() {
        return InputOrigin::Subscription {
            name: entry.post.hook.clone(),
        };
    }
    if let Some(src) = &entry.post.source {
        let room = if src.room_name.is_empty() {
            src.room.clone()
        } else {
            src.room_name.clone()
        };
        return InputOrigin::Sibling {
            room,
            session_name: src.session_name.clone(),
        };
    }
    match &entry.from {
        Principal::Owner => InputOrigin::Owner,
        Principal::Engine => InputOrigin::Engine,
        Principal::Service { name } if name.is_empty() => InputOrigin::Engine,
        Principal::Service { name } => InputOrigin::Service { name: name.clone() },
        Principal::Session { session } => InputOrigin::Session {
            session_id: session.clone(),
            name: tree
                .sessions
                .get(session)
                .map_or_else(|| session.clone(), |s| s.name.clone()),
        },
    }
}
pub(crate) enum ClaimedWake {
    Run(WakeAction),
    Reconcile(ActiveTurn),
}

pub(crate) struct ClaimCheck<'a> {
    pub ids: (&'a str, &'a str),
    pub turn_id: &'a str,
    pub resumed: bool,
}

pub(crate) async fn gate_claim<H: Host + ?Sized>(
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

pub(crate) async fn claim_turn<H: Host + ?Sized>(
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
    drop(rt);
    start_claimed(state, host, (room_id, session_id), &turn_id).await
}

async fn start_claimed<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    turn_id: &str,
) -> Result<Option<ClaimedWake>, HostError> {
    let start = crate::availability::defer_start(state, host, room_id, session_id).await?;
    let crate::availability::Startability::Ready {
        profile,
        model,
        signal,
    } = start
    else {
        return Ok(None);
    };
    let claimed = match claim_ready(state, host, (room_id, session_id), &profile, signal).await {
        Ok(claimed) => claimed,
        Err(error) => {
            return settle_failed_claim(state, host, (room_id, session_id, turn_id), error).await;
        }
    };
    let Some(claimed) = claimed else {
        return Ok(None);
    };
    let Claimed {
        room,
        rt,
        tree,
        step_budget,
    } = claimed;
    let request = FreshClaim {
        ids: (room_id, session_id, turn_id),
        step_budget,
        model,
        signal,
    };
    let committed = commit_fresh_turn(state, host, &tree, &request, rt).await;
    drop(room);
    let Some((inputs, direct_steers)) = committed? else {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
        return Ok(None);
    };
    release_pending_for(state, host, room_id, session_id).await;
    let action = prepare_claimed_start(host, request, inputs, direct_steers).await;
    Ok(Some(ClaimedWake::Run(action)))
}

async fn settle_failed_claim<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id, turn_id): (&str, &str, &str),
    error: HostError,
) -> Result<Option<ClaimedWake>, HostError> {
    let mut pending = PendingSettlement::failed(error.message);
    pending.input_recorded = false;
    pending.deferred_pre_dispatch = true;
    turn_settlement::settle(state, host, (room_id, session_id, turn_id), pending).await?;
    Ok(None)
}

struct Claimed {
    room: tokio::sync::OwnedMutexGuard<()>,
    rt: Session,
    tree: RoomTree,
    step_budget: Option<u32>,
}

async fn claim_ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    profile: &str,
    signal: u64,
) -> Result<Option<Claimed>, HostError> {
    let room = state.gate(&room_key(room_id)).hold_owned().await;
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree) = get_tree_for_room(host, &meta).await? else {
        return Ok(None);
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return Ok(None);
    };
    if meta.paused || sess.state == SessionState::Closed || sess.has_handler() {
        return Ok(None);
    }
    if sess.profile.trim() != profile || state.availability_signal() != signal {
        drop(room);
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
        return Ok(None);
    }
    let step_budget = sess.step_budget.filter(|&n| n > 0);
    let rt = load_session(state, host, room_id, session_id).await?;
    if rt.value.paused || rt.value.active_turn.is_some() || !has_pending_wake(&rt.value) {
        return Ok(None);
    }
    if let Some(deadline) = pending_batch_deadline(&rt.value, host.now_ms()) {
        drop(rt);
        drop(room);
        schedule_batch_wake(host, room_id, session_id, deadline).await;
        return Ok(None);
    }
    Ok(Some(Claimed {
        room,
        rt,
        tree,
        step_budget,
    }))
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

struct FreshClaim<'a> {
    ids: (&'a str, &'a str, &'a str),
    step_budget: Option<u32>,
    model: Result<Box<TurnModel>, HostError>,
    signal: u64,
}

async fn commit_fresh_turn<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    tree: &RoomTree,
    request: &FreshClaim<'_>,
    mut rt: Session,
) -> Result<Option<(ClaimedInputs, Vec<SteerItem>)>, HostError> {
    let (room_id, session_id, turn_id) = request.ids;
    let claim = Claim {
        room_id,
        viewer: session_id,
        tree,
        turn_id,
        steered: false,
    };
    let direct_steers = rt.value.queued_steers.clone();
    let mut inputs = prepare_pending_steers(host, &mut rt.value, &claim).await?;
    let jobs = std::mem::take(&mut inputs.jobs);
    rt.value.pending_job_releases.extend(jobs);
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: host.now_ms(),
        start_feed_seq: rt.value.watermark,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    if state.availability_signal() != request.signal {
        return Ok(None);
    }
    rt.save(host).await?;
    Ok(Some((inputs, direct_steers)))
}

async fn prepare_claimed_start<H: Host + ?Sized>(
    host: &H,
    request: FreshClaim<'_>,
    inputs: ClaimedInputs,
    direct_steers: Vec<SteerItem>,
) -> WakeAction {
    let (_, session_id, turn_id) = request.ids;
    let ClaimedInputs { items, posts, .. } = inputs;
    let activity = crate::activity::wake_text(&posts, direct_steers.len());
    let anchor_seq = crate::activity::append(host, session_id, activity).await;
    let (prompt, spans, images, attachments) = crate::input_provenance::collect_turn_items(items);
    let provenance = anchor_seq
        .filter(|_| !spans.is_empty())
        .map(|after_seq| crate::input_provenance::InitialProvenance { after_seq, spans });
    WakeAction::Start {
        turn_id: turn_id.to_owned(),
        prompt,
        direct_steers,
        images,
        attachments,
        step_budget: request.step_budget,
        provenance,
        model: request.model,
    }
}
