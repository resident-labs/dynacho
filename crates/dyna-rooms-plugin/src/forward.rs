use dyna_room::render::wrap_outside;
use dyna_room::time::utc_minute;
use dyna_room::types::Principal;

use crate::host::{Host, HostError};
use crate::models::FeedEntry;
use crate::store::{self, get_meta, get_room_ids, get_tree};

pub(crate) async fn find<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    event_id: &str,
) -> Result<(FeedEntry, String), HostError> {
    let others = get_room_ids(host).await?;
    let rooms = std::iter::once(room_id).chain(
        others
            .iter()
            .map(String::as_str)
            .filter(|other| *other != room_id),
    );
    for room in rooms {
        let feed = store::read_feed(host, room, 0, None).await?;
        if let Some(entry) = feed.into_iter().find(|e| e.id == event_id) {
            return Ok((entry, room.to_owned()));
        }
    }
    Err(HostError::new("not_found", format!("no post {event_id}")))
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
    event_id: &str,
    note: &str,
) -> Result<String, HostError> {
    let (entry, origin) = find(host, room_id, event_id).await?;
    if entry.post.text.trim().is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "a post with no text cannot be forwarded",
        ));
    }
    let author = author(host, &origin, &entry.from).await?;
    if origin == room_id && entry.post.source.is_none() {
        return Ok(build(&author, entry.created_at_ms, &entry.post.text, note));
    }
    let (source, who) = match &entry.post.source {
        Some(src) if !src.room_name.is_empty() => (src.room_name.clone(), src.session_name.clone()),
        Some(src) => (src.room.clone(), src.session_name.clone()),
        None => {
            let name = get_meta(host, &origin).await?.map(|meta| meta.name);
            (name.unwrap_or(origin), author)
        }
    };
    let text = wrap_outside(&format!("room {source}"), &who, &entry.post.text);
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
