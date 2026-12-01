use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use super::{events, nodes};
use crate::host::Host;
use crate::rooms;

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    busy: bool,
) -> Vec<UiNode> {
    let Ok(feed) = rooms::owner_pending(host, room_id, session_id).await else {
        return Vec::new();
    };
    let note = if busy {
        "Queued · it reads this next"
    } else {
        "Queued"
    };
    feed.iter()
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
