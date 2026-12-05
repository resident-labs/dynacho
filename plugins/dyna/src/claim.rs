use std::collections::HashMap;

use dyna_room::input_provenance::InputOrigin;
use dyna_room::render::{frame_reply, input_frame_for_delivery, render_input_with_body_span};
use dyna_room::settle::{NoticeKind, mark_superseded_notices};
use dyna_room::types::{Delivery, DeliveryState, Principal, ReplyKind, SessionState};

use crate::activity::ClaimedPost;
use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError};
use crate::models::{ClaimedOrigin, FeedEntry, RoomTree, SessionRuntime, SteerItem};
use crate::{resp, store};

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
}

pub(crate) async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
) -> Result<ClaimedInputs, HostError> {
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
        return Ok(ClaimedInputs { items, posts });
    };
    let feed = store::read_feed(host, claim.room_id, min_seq.saturating_sub(1), None).await?;
    let by_seq: HashMap<u64, &FeedEntry> = feed.iter().map(|e| (e.seq, e)).collect();
    let kinds: HashMap<u64, NoticeKind> = by_seq
        .iter()
        .filter_map(|(&seq, e)| e.notice_kind.clone().map(|k| (seq, k)))
        .collect();
    if !kinds.is_empty() {
        mark_superseded_notices(&mut rt.open_deliveries, claim.viewer, &kinds);
    }
    for delivery in &mut rt.open_deliveries {
        if !claimable(delivery) {
            continue;
        }
        delivery.state = DeliveryState::Taken;
        delivery.turn = Some(claim.turn_id.to_owned());
        delivery.steered = claim.steered;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            if let Some(NoticeKind::JobCompletion(job)) = &entry.notice_kind {
                resp::release(host, claim.viewer, resp::KIND_JOB, &job.id).await?;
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
    Ok(ClaimedInputs { items, posts })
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
