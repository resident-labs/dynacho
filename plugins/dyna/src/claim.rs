use std::collections::{BTreeSet, HashMap};

use dyna_room::deliver::last_reply_post;
use dyna_room::input_provenance::InputOrigin;
use dyna_room::render::{
    frame_final_reply, frame_multiple_replies, input_frame_for_delivery, render_input_with_body_span,
};
use dyna_room::settle::{NoticeKind, mark_superseded_notices};
use dyna_room::types::{
    Conversation, Delivery, DeliveryState, Principal, ReplyKind, SessionState, Surface,
};

use crate::activity::ClaimedPost;
use crate::api::RoomsState;
use crate::fold::{Session, load_session};
use crate::host::{Host, HostError};
use crate::models::{ActiveTurn, ClaimedOrigin, FeedEntry, RoomTree, SessionRuntime, SteerItem};
use crate::store::{self, generate_id, get_meta, get_tree_for_room};
use crate::turn_handoff::WakeAction;
use crate::turn_settlement::{self, PendingSettlement};
use crate::waiting::has_pending_wake;
use crate::wake::pending_batch_deadline;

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
    pub take_queued: bool,
}

impl Claim<'_> {
    fn takes(&self, delivery: &Delivery) -> bool {
        delivery.to.session_id() == Some(self.viewer)
            && delivery.state == DeliveryState::Pending
            && (!self.steered || delivery.wake)
    }

    fn may_inherit(&self, delivery: &Delivery, carried: bool) -> bool {
        delivery.reply.kind == ReplyKind::None
            && (carried || (self.steered && delivery.surface == Surface::Engine))
    }
}

async fn inherited_reply<H: Host + ?Sized>(
    host: &H,
    rt: &SessionRuntime,
    claim: &Claim<'_>,
    carried: bool,
) -> Result<Option<String>, HostError> {
    if !rt
        .open_deliveries
        .iter()
        .any(|d| claim.takes(d) && claim.may_inherit(d, carried))
    {
        return Ok(None);
    }
    let inputs = rt.open_deliveries.iter().filter(|d| {
        d.to.session_id() == Some(claim.viewer)
            && (claim.takes(d)
                || (d.state == DeliveryState::Taken && d.turn.as_deref() == Some(claim.turn_id)))
            && d.reply.kind == ReplyKind::Final
    });
    let mut routes = rt
        .replies_owed
        .iter()
        .chain(inputs.map(|d| &d.reply))
        .filter(|r| r.target.is_some());
    let Some(route) = routes.clone().find(|r| r.kind == ReplyKind::Final) else {
        return Ok(None);
    };
    let active = rt
        .active_turn
        .as_ref()
        .filter(|a| a.turn_id == claim.turn_id);
    let (posts, ended) =
        crate::wake::load_turn_posts(host, claim.room_id, claim.viewer, active).await?;
    if !ended.is_empty() {
        return Ok(None);
    }
    if routes
        .clone()
        .any(|r| r.home != route.home || r.target != route.target)
    {
        let includes_feed = routes.any(|r| r.home == Conversation::Feed);
        return Ok(Some(frame_multiple_replies(includes_feed).to_owned()));
    }
    let posted = last_reply_post(route, &posts, claim.viewer).is_some();
    Ok(Some(frame_final_reply(
        claim.tree,
        claim.viewer,
        route,
        posted,
    )))
}

pub(crate) struct ClaimedInputs {
    pub items: Vec<SteerItem>,
    pub posts: Vec<ClaimedPost>,
    pub jobs: Vec<String>,
}

pub(crate) async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
    retain_files: bool,
) -> Result<ClaimedInputs, HostError> {
    let mut items = if claim.take_queued { std::mem::take(&mut rt.queued_steers) } else { Vec::new() };
    let (mut posts, mut jobs) = (Vec::new(), Vec::new());
    let seqs: BTreeSet<_> = rt.open_deliveries.iter().filter(|d| claim.takes(d)).map(|d| d.seq).collect();
    let (Some(first), Some(last)) = (seqs.first(), seqs.last()) else {
        return Ok(ClaimedInputs { items, posts, jobs });
    };
    let mut by_seq = HashMap::new();
    store::scan_feed(host, claim.room_id, first.saturating_sub(1), *last, |entry| {
        if seqs.contains(&entry.seq) {
            by_seq.insert(entry.seq, entry);
        }
    }).await?;
    let kinds: HashMap<u64, NoticeKind> = by_seq
        .iter()
        .filter_map(|(&seq, e)| e.notice_kind.clone().map(|k| (seq, k)))
        .collect();
    if !kinds.is_empty() {
        mark_superseded_notices(&mut rt.open_deliveries, claim.viewer, &kinds);
    }
    let carried = rt.replies_owed.iter().any(|r| r.kind == ReplyKind::Final);
    let inherited = inherited_reply(host, rt, claim, carried).await?;
    let mut file_posts = Vec::new();
    for delivery in &mut rt.open_deliveries {
        if !claim.takes(delivery) {
            continue;
        }
        delivery.state = DeliveryState::Taken;
        delivery.turn = Some(claim.turn_id.to_owned());
        delivery.steered = claim.steered;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            record_job_release(&mut rt.pending_job_releases, &mut jobs, entry);
            let reply = inherited.as_deref().filter(|_| claim.may_inherit(delivery, carried));
            let (item, post) = delivery_item(host, claim, entry, delivery, reply).await;
            if retain_files && !item.attachments.is_empty() && delivery.attachment_claimed.claim_once() {
                file_posts.push((delivery.seq, items.len()));
            }
            items.push(item);
            posts.push(post);
        }
    }
    rt.delivery_files.retain_claims(
        file_posts.into_iter().map(|(seq, i)| (seq, items[i].attachments.as_slice())),
    );
    Ok(ClaimedInputs { items, posts, jobs })
}

async fn delivery_item<H: Host + ?Sized>(
    host: &H,
    claim: &Claim<'_>,
    entry: &FeedEntry,
    delivery: &Delivery,
    inherited: Option<&str>,
) -> (SteerItem, ClaimedPost) {
    let mut frame = input_frame_for_delivery(claim.tree, claim.viewer, entry, delivery);
    if let Some(reply) = inherited {
        frame.reply = reply.to_owned();
    }
    let (prompt, body_start, body_end) = render_input_with_body_span(&frame, &entry.post);
    let item = SteerItem {
        prompt,
        images: Vec::new(),
        attachments: crate::attachments::claimed_refs(host, claim.room_id, claim.viewer, entry).await,
        origin: Some(ClaimedOrigin {
            origin: entry_origin(claim.tree, entry),
            surface: delivery.surface,
            body_start,
            body_end,
        }),
    };
    let post = ClaimedPost {
        sender: frame.sender,
        surface: delivery.surface,
        wake: delivery.wake,
    };
    (item, post)
}

fn record_job_release(pending: &mut Vec<String>, claimed: &mut Vec<String>, entry: &FeedEntry) {
    if let Some(NoticeKind::JobCompletion(job)) = &entry.notice_kind {
        if !pending.contains(&job.id) {
            pending.push(job.id.clone());
        }
        claimed.push(job.id.clone());
    }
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
    let room = state.gate(&store::room_key(room_id)).hold_owned().await;
    let Some(meta) = get_meta(host, room_id).await? else {
        return Ok(None);
    };
    let Some(tree) = store::get_stored_tree(host, room_id).await? else {
        return Ok(None);
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return Ok(None);
    };
    let Some(profile) = crate::quota_wait::open_profile(sess) else {
        return Ok(None);
    };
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
        return try_unpark_turn(host, &mut rt, sess.step_budget.filter(|&n| n > 0)).await;
    }
    if !has_pending_wake(&rt.value) {
        return Ok(None);
    }
    let deadline = pending_batch_deadline(&rt.value, host.now_ms());
    drop(rt);
    drop(room);
    if let Some(deadline) = deadline {
        state.timers.schedule_batch(host, room_id, session_id, deadline).await;
        return Ok(None);
    }
    let admission = crate::quota_wait::probe(host, session_id, profile).await;
    commit_admission(state, host, (room_id, session_id), profile, admission).await
}

async fn commit_admission<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    (room_id, session_id): (&str, &str),
    profile: &str,
    admission: crate::quota_wait::Admission,
) -> Result<Option<ClaimedWake>, HostError> {
    use crate::quota_wait::{self, Admission};

    let room = state.gate(&store::room_key(room_id)).hold_owned().await;
    let Some(meta) = get_meta(host, room_id).await?.filter(|meta| !meta.paused) else {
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
    let rt = load_session(state, host, room_id, session_id).await?;
    if !quota_wait::fresh(&rt.value) {
        return Ok(None);
    }
    if sess.profile != profile {
        host.spawn_wake(room_id.to_owned(), session_id.to_owned());
        return Ok(None);
    }
    if let Some(deadline) = pending_batch_deadline(&rt.value, host.now_ms()) {
        drop(rt);
        drop(room);
        state.timers.schedule_batch(host, room_id, session_id, deadline).await;
        return Ok(None);
    }
    let previous = quota_wait::get(host, room_id, session_id).await?;
    let ids = (room_id, session_id);
    let model = match admission {
        Admission::Wait(wait) => {
            let changed = quota_wait::update(host, ids, previous.as_ref(), Some(&wait)).await?;
            drop(rt);
            drop(room);
            if changed {
                quota_wait::redraw(host, true).await;
            }
            return Ok(None);
        }
        Admission::Ready(model) => model,
    };
    let cleared = quota_wait::update(host, ids, previous.as_ref(), None).await?;
    let start = FreshStart {
        retain_files: state.attachment_transfer.is_some(),
        room,
        model,
        step_budget: sess.step_budget.filter(|&n| n > 0),
    };
    let action = claim_fresh_turn(host, &tree, ids, start, rt).await?;
    if cleared {
        quota_wait::redraw(host, false).await;
    }
    Ok(Some(ClaimedWake::Run(action)))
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

struct FreshStart {
    retain_files: bool,
    room: tokio::sync::OwnedMutexGuard<()>,
    model: Result<Box<crate::profile::TurnModel>, HostError>,
    step_budget: Option<u32>,
}

async fn claim_fresh_turn<H: Host + ?Sized>(
    host: &H,
    tree: &RoomTree,
    (room_id, session_id): (&str, &str),
    start: FreshStart,
    mut rt: Session,
) -> Result<WakeAction, HostError> {
    let turn_id = generate_id("turn")?;
    let claim = Claim {
        room_id,
        viewer: session_id,
        tree,
        turn_id: &turn_id,
        steered: false,
        take_queued: true,
    };
    let direct_steers = rt.value.queued_steers.clone();
    let ClaimedInputs { items, posts, jobs } =
        claim_pending_steers(host, &mut rt.value, &claim, start.retain_files).await?;
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: host.now_ms(),
        start_feed_seq: rt.value.watermark,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(host).await?;
    crate::job_release::release_claimed(host, room_id, &mut rt, &jobs).await;
    drop(rt);
    drop(start.room);
    let activity = crate::activity::wake_text(&posts, direct_steers.len());
    let anchor_seq = crate::activity::append(host, session_id, activity).await;
    let (prompt, spans, images, attachments) =
        crate::input_provenance::collect_turn_items(items);
    let provenance = anchor_seq
        .filter(|_| !spans.is_empty())
        .map(|after_seq| crate::input_provenance::InitialProvenance { after_seq, spans });
    Ok(WakeAction::Start {
        turn_id,
        prompt,
        direct_steers,
        images,
        attachments,
        step_budget: start.step_budget,
        model: start.model,
        provenance,
    })
}
