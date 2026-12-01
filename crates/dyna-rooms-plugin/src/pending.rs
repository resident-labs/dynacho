use std::collections::HashSet;

use dyna_room::api::OwnerPendingReq;
use dyna_room::types::{DeliveryState, Principal};

use crate::host::{Host, HostError};
use crate::models::{FeedEntry, SessionRuntime};
use crate::store::{self, NS_SESS, get_kv, sess_key};

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    req: OwnerPendingReq,
) -> Result<Vec<FeedEntry>, HostError> {
    let session_id = req.session_id.as_str();
    let rt = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id))
        .await?
        .unwrap_or_default();
    let pending: HashSet<u64> = rt
        .open_deliveries
        .iter()
        .filter(|d| d.state == DeliveryState::Pending)
        .map(|d| d.seq)
        .collect();
    let after = pending
        .iter()
        .min()
        .map_or(rt.watermark, |seq| rt.watermark.min(seq.saturating_sub(1)));
    let feed = store::read_feed(host, &req.room_id, after, None).await?;
    Ok(feed
        .into_iter()
        .filter(|e| e.from == Principal::Owner)
        .filter(|e| {
            pending.contains(&e.seq)
                || (e.seq > rt.watermark
                    && e.deliveries
                        .iter()
                        .any(|d| d.to.session_id() == Some(session_id)))
        })
        .collect())
}
