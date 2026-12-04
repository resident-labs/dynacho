pub(crate) use dyna_room::api::ForwardRef;
use dyna_room::render::wrap_outside;
use dyna_room::time::utc_minute;
use dyna_room::types::{Principal, Surface};

use crate::host::{Host, HostError};
use crate::models::FeedEntry;
use crate::store::{self, get_tree};

const FORWARD_LOOKBACK: u64 = 2000;
const FORWARD_PAGE: usize = 256;

pub(crate) async fn find<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    post: &ForwardRef,
) -> Result<FeedEntry, HostError> {
    let feed = store::read_feed(host, room_id, post.seq.saturating_sub(1), Some(1)).await?;
    feed.into_iter()
        .find(|e| e.seq == post.seq && e.id == post.event_id)
        .ok_or_else(|| HostError::new("not_found", format!("no post {}", post.event_id)))
}

pub(crate) async fn find_by_id<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    event_id: &str,
) -> Result<FeedEntry, HostError> {
    let head = latest_feed_seq(host, room_id).await?;
    let floor = head.saturating_sub(FORWARD_LOOKBACK);
    let mut end = head;
    while end > floor {
        let after = end.saturating_sub(FORWARD_PAGE as u64).max(floor);
        let batch = store::read_feed(host, room_id, after, Some(FORWARD_PAGE)).await?;
        if let Some(found) = batch.into_iter().rev().find(|e| e.id == event_id) {
            return Ok(found);
        }
        end = after;
    }
    Err(HostError::new("not_found", format!("no post {event_id}")))
}

async fn latest_feed_seq<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<u64, HostError> {
    let mut cursor = store::feed_head(host, room_id).await?.unwrap_or_default();
    loop {
        let page = store::read_feed(host, room_id, cursor, Some(FORWARD_PAGE)).await?;
        let Some(last) = page.last() else {
            return Ok(cursor);
        };
        if last.seq <= cursor {
            return Err(HostError::new(
                "feed_cursor",
                "Room feed cursor did not advance",
            ));
        }
        cursor = last.seq;
    }
}

pub(crate) async fn author<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    from: &Principal,
) -> Result<String, HostError> {
    Ok(match from {
        Principal::Owner => "owner".to_owned(),
        Principal::Engine => "engine".to_owned(),
        Principal::Service { name } => name.clone(),
        Principal::Session { session } => get_tree(host, room_id)
            .await?
            .and_then(|tree| tree.sessions.get(session).map(|s| s.name.clone()))
            .unwrap_or_else(|| session.clone()),
    })
}

pub(crate) async fn quote<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    post: &ForwardRef,
    note: &str,
) -> Result<String, HostError> {
    let entry = find(host, room_id, post).await?;
    quote_entry(host, room_id, &entry, note).await
}

pub(crate) async fn quote_for_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    event_id: &str,
    note: &str,
) -> Result<String, HostError> {
    let entry = find_by_id(host, room_id, event_id).await?;
    let allowed = match entry.surface {
        Surface::Feed => true,
        Surface::Dm => {
            entry.from.session_id() == Some(session_id)
                || entry
                    .deliveries
                    .iter()
                    .any(|d| d.to.session_id() == Some(session_id))
        }
        _ => false,
    };
    if !allowed {
        let message = if entry.surface == Surface::Dm {
            "a DM post can be forwarded only from your own room"
        } else {
            "only feed posts and your own DMs can be forwarded"
        };
        return Err(HostError::new("forbidden", message));
    }
    quote_entry(host, room_id, &entry, note).await
}

async fn quote_entry<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    entry: &FeedEntry,
    note: &str,
) -> Result<String, HostError> {
    if entry.post.text.trim().is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "a post with no text cannot be forwarded",
        ));
    }
    let Some(src) = &entry.post.source else {
        let author = author(host, room_id, &entry.from).await?;
        return Ok(build(&author, entry.created_at_ms, &entry.post.text, note));
    };
    let source = if src.room_name.is_empty() {
        &src.room
    } else {
        &src.room_name
    };
    let who = &src.session_name;
    let text = wrap_outside(&format!("room {source}"), who, &entry.post.text);
    let from = format!("{who} in {source}");
    Ok(build(&from, entry.created_at_ms, &text, note))
}

pub(crate) fn build(from: &str, at_ms: i64, text: &str, note: &str) -> String {
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| format!("> {line}").trim_end_matches(' ').to_owned())
        .collect();
    let mut quote = format!(
        "> **Forwarded from {from}** · {} UTC\n>\n{}",
        utc_minute(at_ms),
        lines.join("\n")
    );
    if !note.trim().is_empty() {
        quote.push_str("\n\n");
        quote.push_str(note);
    }
    quote
}
