use std::collections::HashMap;

use dyna_room::render::render_post;
use dyna_room::types::{Delivery, DeliveryState};

use crate::host::{Host, HostError};
use crate::models::{FeedEntry, SessionRuntime, SteerItem};
use crate::store;

pub(crate) struct Claim<'a> {
    pub turn_id: &'a str,
    pub steered: bool,
    pub sent_at: Option<(u64, u32)>,
}

pub(crate) async fn claim_pending_steers<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    rt: &mut SessionRuntime,
    claim: &Claim<'_>,
) -> Result<Vec<SteerItem>, HostError> {
    let mut items: Vec<SteerItem> = std::mem::take(&mut rt.queued_steers);
    let resendable = |d: &Delivery| {
        d.state == DeliveryState::Pending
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
    let feed = store::read_feed(host, room_id, min_seq.saturating_sub(1), None).await?;
    let by_seq: HashMap<u64, &FeedEntry> = feed.iter().map(|e| (e.seq, e)).collect();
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
        delivery.queue = None;
        delivery.steered = claim.steered;
        if let Some(entry) = by_seq.get(&delivery.seq) {
            items.push(SteerItem {
                prompt: render_post(&entry.post),
                images: Vec::new(),
            });
        }
    }
    Ok(items)
}
