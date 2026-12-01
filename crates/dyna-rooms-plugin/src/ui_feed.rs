use dyna_room::types::Principal;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};
use serde_json::json;

use crate::chat::{events, nodes};
use crate::host::{Host, HostError};
use crate::models::FeedEntry;
use crate::ops::SessionSummary;
use crate::store::{self, NS_INDEX};

const FEED_TAIL: u64 = 50;

pub(crate) async fn window<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<FeedEntry>, HostError> {
    let head: Option<u64> = store::get_kv(host, NS_INDEX, &store::feed_head_key(room_id)).await?;
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let tail = head.saturating_sub(FEED_TAIL) / FEED_TAIL * FEED_TAIL;
    store::read_feed(host, room_id, tail, Some(2 * FEED_TAIL as usize)).await
}

pub(crate) fn build(entries: &[FeedEntry], sessions: &[SessionSummary]) -> Vec<UiNode> {
    let mut out = Vec::new();
    let mut run = Vec::new();
    let mut run_from: Option<&str> = None;
    for entry in entries {
        let Principal::Session { session } = &entry.from else {
            events::flush_assistant_turn(&mut run, &mut out);
            run_from = None;
            out.push(other_entry(entry));
            continue;
        };
        if run_from != Some(session.as_str()) {
            events::flush_assistant_turn(&mut run, &mut out);
            let name = session_name(session, sessions);
            run.push(nodes::bold(name, TextSize::Xs, UiTone::Muted));
            run_from = Some(session.as_str());
        }
        let event = as_event(entry, "assistant_message");
        run.push(events::assistant_message(&event, true));
    }
    events::flush_assistant_turn(&mut run, &mut out);
    out
}

fn other_entry(entry: &FeedEntry) -> UiNode {
    let text = &entry.post.text;
    match &entry.from {
        Principal::Owner => events::user_message(&as_event(entry, "user_message")),
        Principal::Service { name } => {
            nodes::text(format!("{name}: {text}"), TextSize::Xs, UiTone::Muted)
        }
        _ => nodes::text(text.as_str(), TextSize::Xs, UiTone::Muted),
    }
}

fn as_event(entry: &FeedEntry, kind: &str) -> SessionEvent {
    SessionEvent {
        seq: entry.seq,
        session_id: String::new(),
        kind: kind.to_owned(),
        payload: json!({ "content": entry.post.text }),
    }
}

fn session_name(session: &str, sessions: &[SessionSummary]) -> String {
    sessions
        .iter()
        .find(|s| s.session.id == session)
        .map_or_else(|| "Former session".to_owned(), |s| s.session.name.clone())
}
