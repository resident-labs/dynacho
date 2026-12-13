use std::collections::HashSet;

use dyna_room::api::OwnerPendingReq;
use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, DeliveryState, Principal, Surface};

use crate::host::{Host, HostError};
use crate::models::{FeedEntry, SessionRuntime};
use crate::store::{self, NS_SESS, get_kv, sess_key};

pub(crate) async fn pending_entries<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    wake_only: bool,
) -> Result<Vec<FeedEntry>, HostError> {
    let rt = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id))
        .await?
        .unwrap_or_default();
    let pending: HashSet<u64> = rt
        .open_deliveries
        .iter()
        .filter(|d| d.state == DeliveryState::Pending && (!wake_only || d.wake))
        .map(|d| d.seq)
        .collect();
    let after = pending
        .iter()
        .min()
        .map_or(rt.watermark, |seq| rt.watermark.min(seq.saturating_sub(1)));
    let feed = store::read_feed(host, room_id, after, None).await?;
    Ok(feed
        .into_iter()
        .filter(|e| {
            pending.contains(&e.seq)
                || (e.seq > rt.watermark
                    && e.deliveries
                        .iter()
                        .any(|d| d.to.session_id() == Some(session_id) && (!wake_only || d.wake)))
        })
        .collect())
}

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    req: OwnerPendingReq,
) -> Result<Vec<FeedEntry>, HostError> {
    let mut entries = pending_entries(host, &req.room_id, &req.session_id, false).await?;
    entries.retain(|e| e.from == Principal::Owner);
    Ok(entries)
}

pub(crate) async fn owner_dm_notice<H: Host + ?Sized>(
    host: &H,
    req: OwnerPendingReq,
) -> Result<Option<FeedEntry>, HostError> {
    let Some(seq) = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(&req.session_id))
        .await?
        .and_then(|rt| rt.owner_dm_notice_seq)
    else {
        return Ok(None);
    };
    let entry = store::read_feed(host, &req.room_id, seq.saturating_sub(1), Some(1)).await?;
    Ok(entry.into_iter().find(|e| {
        e.seq == seq
            && e.notice_kind == Some(NoticeKind::BlankFinalReply)
            && e.from == Principal::Engine
            && e.surface == Surface::Engine
            && e.post.mentions == [Principal::Owner]
            && matches!(&e.post.home, Conversation::Dm { session } if session == &req.session_id)
    }))
}
