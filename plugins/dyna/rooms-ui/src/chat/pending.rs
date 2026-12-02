use dyna_room::api::FeedEntry;
use dyna_room::types::Surface;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use super::{events, nodes};
use crate::host::Host;
use crate::rooms;

const TURN_FAILED_PREFIX: &str = "turn failed:";

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    busy: bool,
    last_transcript_error: Option<&str>,
) -> Vec<UiNode> {
    let Ok(pending) = rooms::owner_pending(host, room_id, session_id).await else {
        return Vec::new();
    };
    if pending.is_empty() {
        return Vec::new();
    }
    let min_seq = pending.iter().map(|e| e.seq).min().unwrap_or(0);
    let failures: Vec<FeedEntry> = rooms::read_feed(host, room_id, min_seq, None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|e| is_session_turn_failure(e, session_id))
        .collect();
    let latest_failure_seq = failures.iter().map(|e| e.seq).max();
    let mut items: Vec<(u64, UiNode)> = Vec::with_capacity(pending.len() + failures.len());
    for entry in &pending {
        let failed = latest_failure_seq.is_some_and(|seq| entry.seq < seq);
        items.push((entry.seq, pending_bubble(entry, busy, failed)));
    }
    for entry in &failures {
        let message = failure_message(&entry.post.text);
        if last_transcript_error == Some(message) {
            continue;
        }
        items.push((entry.seq, events::error_card(message)));
    }
    items.sort_by_key(|(seq, _)| *seq);
    items.into_iter().map(|(_, node)| node).collect()
}

fn is_session_turn_failure(entry: &FeedEntry, session_id: &str) -> bool {
    entry.from.session_id() == Some(session_id)
        && entry.surface == Surface::Session
        && entry.post.text.starts_with(TURN_FAILED_PREFIX)
}

fn failure_message(text: &str) -> &str {
    let rest = text.strip_prefix(TURN_FAILED_PREFIX).unwrap_or(text).trim();
    if rest.is_empty() { text } else { rest }
}

fn pending_bubble(entry: &FeedEntry, busy: bool, failed: bool) -> UiNode {
    let (label, tone) = if failed {
        ("Not delivered", UiTone::Danger)
    } else if busy {
        ("Queued · it reads this next", UiTone::Muted)
    } else {
        ("Queued", UiTone::Muted)
    };
    let note = nodes::text(label, TextSize::Xs, tone);
    events::user_bubble(
        &format!("dm-{}", entry.seq),
        &entry.post.text,
        Vec::new(),
        Some(note),
    )
}
