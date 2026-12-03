use std::collections::HashMap;

use dyna_room::render::{frame_reply, input_frame_for_delivery, render_input};
use dyna_room::settle::{NoticeKind, mark_superseded_notices};
use dyna_room::types::{Delivery, DeliveryState, ReplyKind};

use crate::host::{Host, HostError};
use crate::models::{FeedEntry, RoomTree, SessionRuntime, SteerItem};
use crate::store;

pub(crate) struct Claim<'a> {
    pub room_id: &'a str,
    pub viewer: &'a str,
    pub tree: &'a RoomTree,
    pub turn_id: &'a str,
    pub steered: bool,
    pub sent_at: Option<(u64, u32)>,
}

pub(crate) async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
) -> Result<Vec<SteerItem>, HostError> {
    let mut items: Vec<SteerItem> = std::mem::take(&mut rt.queued_steers);
    let resendable = |d: &Delivery| {
        (d.state == DeliveryState::Pending && (!claim.steered || d.wake))
            || (claim.sent_at.is_some() && matches!(d.state, DeliveryState::Sent { .. }))
    };
    let min_seq = rt
        .open_deliveries
        .iter()
        .filter(|d| resendable(d))
        .map(|d| d.seq)
        .min();
    let Some(min_seq) = min_seq else {
        return Ok(items);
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
        if !resendable(delivery) {
            continue;
        }
        delivery.state = claim
            .sent_at
            .map_or(DeliveryState::Taken, |(turn_id, step)| DeliveryState::Sent {
                turn_id,
                step,
            });
        delivery.turn = Some(claim.turn_id.to_owned());
        delivery.steered = claim.steered;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            let mut frame = input_frame_for_delivery(claim.tree, claim.viewer, entry, delivery);
            if delivery.reply.kind == ReplyKind::None
                && let Some(owed) = rt.replies_owed.iter().find(|r| r.kind == ReplyKind::Final)
            {
                frame.reply = frame_reply(claim.tree, claim.viewer, owed);
            }
            items.push(SteerItem {
                prompt: render_input(&frame, &entry.post),
                images: Vec::new(),
                attachments: crate::attachments::entry_attachments(entry).to_vec(),
            });
        }
    }
    Ok(items)
}
