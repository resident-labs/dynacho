use std::collections::HashSet;

use dyna_room::types::{DeliveryState, Principal};
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use super::{events, nodes};
use crate::host::Host;
use crate::models::SessionRuntime;
use crate::store::{self, NS_SESS, get_kv, sess_key};

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Vec<UiNode> {
    let rt = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id))
        .await
        .ok()
        .flatten()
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
    let Ok(feed) = store::read_feed(host, room_id, after, None).await else {
        return Vec::new();
    };
    let note = if rt.active_turn.is_some() {
        "Queued · it reads this next"
    } else {
        "Queued"
    };
    feed.iter()
        .filter(|e| e.from == Principal::Owner)
        .filter(|e| {
            pending.contains(&e.seq)
                || (e.seq > rt.watermark
                    && e.deliveries
                        .iter()
                        .any(|d| d.to.session_id() == Some(session_id)))
        })
        .map(|e| {
            let note = nodes::text(note, TextSize::Xs, UiTone::Muted);
            events::user_bubble(
                &format!("dm-{}", e.seq),
                &e.post.text,
                Vec::new(),
                Some(note),
            )
        })
        .collect()
}
