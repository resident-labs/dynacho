use dyna_room::api::OwnerPendingReq;
use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, DeliveryState, Principal, Surface};

use crate::host::{Host, HostError};
use crate::models::{FeedEntry, SessionRuntime};
use crate::store::{self, NS_SESS, get_kv, sess_key};

pub(crate) async fn visit_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    wake_only: bool,
    mut stop: impl FnMut(FeedEntry) -> bool,
) -> Result<(), HostError> {
    let rt = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id))
        .await?
        .unwrap_or_default();
    let mut folded = rt.open_deliveries;
    folded.retain(|d| d.state == DeliveryState::Pending && (!wake_only || d.wake));
    folded.sort_unstable_by_key(|d| d.seq);
    if let (Some(first), Some(last)) = (folded.first(), folded.last())
        && store::feed_any(
            host,
            room_id,
            first.seq.saturating_sub(1),
            last.seq,
            |entry| folded.binary_search_by_key(&entry.seq, |d| d.seq).is_ok() && stop(entry),
        )
        .await?
    {
        return Ok(());
    }
    store::feed_any(host, room_id, rt.watermark, u64::MAX, |entry| {
        entry
            .deliveries
            .iter()
            .any(|d| d.to.session_id() == Some(session_id) && (!wake_only || d.wake))
            && stop(entry)
    })
    .await?;
    Ok(())
}

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    req: OwnerPendingReq,
) -> Result<Vec<FeedEntry>, HostError> {
    let mut entries = Vec::new();
    visit_pending(host, &req.room_id, &req.session_id, false, |entry| {
        if entry.from == Principal::Owner {
            entries.push(entry);
        }
        false
    })
    .await?;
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
