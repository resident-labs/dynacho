use std::collections::HashMap;

use dyna_room::types::Principal;
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::history;
use crate::host::{Host, HostError};
use crate::models::FeedEntry;
use crate::store;
use crate::tools::ok_tool;

const PAGE: usize = 256;
const SCAN_PAGES: usize = 8;
const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 20;
const ITEM_TEXT_CAP: usize = 512;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Seq,
    Before,
    After,
    Around,
}

pub(crate) struct Request {
    pub mode: Mode,
    pub seq: u64,
    pub limit: Option<usize>,
    pub offset: usize,
}

struct Names(HashMap<String, String>);

impl Names {
    fn principal(&self, principal: &Principal) -> String {
        match principal {
            Principal::Owner => "owner".to_owned(),
            Principal::Engine => "engine".to_owned(),
            Principal::Service { name } => name.clone(),
            Principal::Session { session } => self
                .0
                .get(session)
                .cloned()
                .unwrap_or_else(|| session.clone()),
        }
    }

    fn meta(&self, entry: &FeedEntry) -> Map<String, Value> {
        let mentions: Vec<String> = entry
            .post
            .mentions
            .iter()
            .map(|mention| self.principal(mention))
            .collect();
        let source = entry
            .post
            .source
            .as_ref()
            .map(|src| json!({"room": src.room_name, "session": src.session_name}));
        let Value::Object(map) = json!({
            "seq": entry.seq,
            "id": entry.id,
            "from": self.principal(&entry.from),
            "created_at_ms": entry.created_at_ms,
            "mentions": mentions,
            "source": source,
        }) else {
            return Map::new();
        };
        map
    }

    fn summary(&self, entry: &FeedEntry) -> Value {
        let text = entry.post.text.as_str();
        let end = text.floor_char_boundary(ITEM_TEXT_CAP.min(text.len()));
        let mut item = self.meta(entry);
        item.insert("text".to_owned(), json!(&text[..end]));
        item.insert("truncated".to_owned(), json!(end < text.len()));
        Value::Object(item)
    }
}

struct Window {
    seq: u64,
    before: Vec<FeedEntry>,
    anchor: Option<FeedEntry>,
    after: Vec<FeedEntry>,
    prev: Option<u64>,
    next: Option<u64>,
}

impl Window {
    fn render(&self, names: &Names) -> InvokeToolRes {
        let items: Vec<Value> = self
            .before
            .iter()
            .chain(&self.anchor)
            .chain(&self.after)
            .map(|entry| names.summary(entry))
            .collect();
        let body = json!({
            "items": items, "prev_before_seq": self.prev, "next_after_seq": self.next
        });
        ok_tool("room feed page", body.to_string())
    }

    fn trim(&mut self) -> bool {
        if !self.after.is_empty() && self.after.len() >= self.before.len() {
            self.after.pop();
            self.next = Some(self.after.last().map_or(self.seq, |entry| entry.seq));
            return true;
        }
        if self.before.is_empty() {
            return false;
        }
        self.before.remove(0);
        self.prev = Some(self.before.first().map_or(self.seq, |entry| entry.seq));
        true
    }
}

pub(crate) async fn read<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    req: Request,
) -> Result<InvokeToolRes, HostError> {
    let names = room_names(host, room_id).await?;
    if matches!(req.mode, Mode::Seq) {
        return exact(host, room_id, &names, &req).await;
    }
    if req.offset != 0 {
        return Err(HostError::new(
            "invalid_offset",
            "offset applies only to mode seq",
        ));
    }
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(HostError::new(
            "invalid_history_args",
            format!("limit must be between 1 and {MAX_LIMIT}"),
        ));
    }
    let mut window = window(host, room_id, &req, limit).await?;
    while !history::fits(&window.render(&names))? {
        if !window.trim() {
            return Err(HostError::new(
                "history_size",
                "history response exceeds the byte limit",
            ));
        }
    }
    Ok(window.render(&names))
}

async fn window<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    req: &Request,
    limit: usize,
) -> Result<Window, HostError> {
    let seq = req.seq;
    let mut window = Window {
        seq,
        before: Vec::new(),
        anchor: None,
        after: Vec::new(),
        prev: None,
        next: None,
    };
    let (want_before, want_after) = match req.mode {
        Mode::Before => (limit, 0),
        Mode::After => (0, limit),
        _ => (limit / 2, limit - limit / 2 - 1),
    };
    if matches!(req.mode, Mode::Around) {
        window.anchor = entry_at(host, room_id, seq).await?;
    }
    if !matches!(req.mode, Mode::After) {
        (window.before, window.prev) = scan_before(host, room_id, seq, want_before).await?;
    }
    if !matches!(req.mode, Mode::Before) {
        (window.after, window.next) = scan_after(host, room_id, seq, want_after).await?;
    }
    Ok(window)
}

async fn exact<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    names: &Names,
    req: &Request,
) -> Result<InvokeToolRes, HostError> {
    let Some(entry) = entry_at(host, room_id, req.seq).await? else {
        return Err(HostError::new(
            "history_not_found",
            "no visible room feed post at that sequence",
        ));
    };
    history::paged_text(
        &entry.post.text,
        req.offset,
        "room feed post",
        |chunk, next| {
            let mut item = names.meta(&entry);
            item.insert("text".to_owned(), json!(chunk));
            item.insert("next_offset".to_owned(), json!(next));
            Value::Object(item)
        },
    )
}

async fn room_names<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<Names, HostError> {
    let tree = store::get_tree(host, room_id).await?;
    Ok(Names(
        tree.map(|tree| {
            tree.sessions
                .values()
                .map(|session| (session.id.clone(), session.name.clone()))
                .collect()
        })
        .unwrap_or_default(),
    ))
}

async fn entry_at<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    seq: u64,
) -> Result<Option<FeedEntry>, HostError> {
    let page = store::read_feed(host, room_id, seq.saturating_sub(1), Some(1)).await?;
    Ok(page
        .into_iter()
        .find(|entry| entry.seq == seq && entry.is_room_feed()))
}

fn advance(after: u64, entry: &FeedEntry) -> Result<u64, HostError> {
    if entry.seq <= after {
        return Err(HostError::new(
            "feed_cursor",
            "Room feed cursor did not advance",
        ));
    }
    Ok(entry.seq)
}

async fn read_range<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    lower: u64,
    upper: u64,
) -> Result<Vec<FeedEntry>, HostError> {
    let mut out = Vec::new();
    let mut after = lower.saturating_sub(1);
    loop {
        let page = store::read_feed(host, room_id, after, Some(PAGE)).await?;
        let count = page.len();
        for entry in page {
            after = advance(after, &entry)?;
            if entry.seq >= upper {
                return Ok(out);
            }
            out.push(entry);
        }
        if count < PAGE {
            return Ok(out);
        }
    }
}

async fn scan_before<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    anchor: u64,
    want: usize,
) -> Result<(Vec<FeedEntry>, Option<u64>), HostError> {
    let mut upper = anchor;
    let mut found: Vec<FeedEntry> = Vec::new();
    let mut windows = 0;
    while upper > 1 && found.len() < want && windows < SCAN_PAGES {
        let lower = upper.saturating_sub(PAGE as u64).max(1);
        let mut chunk = read_range(host, room_id, lower, upper).await?;
        chunk.retain(FeedEntry::is_room_feed);
        chunk.append(&mut found);
        found = chunk;
        upper = lower;
        windows += 1;
    }
    if found.len() > want {
        found.drain(..found.len() - want);
        upper = found.first().map_or(upper, |entry| entry.seq);
    }
    Ok((found, (upper > 1).then_some(upper)))
}

async fn scan_after<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    anchor: u64,
    want: usize,
) -> Result<(Vec<FeedEntry>, Option<u64>), HostError> {
    if want == 0 {
        return Ok((Vec::new(), Some(anchor)));
    }
    let mut after = anchor;
    let mut found = Vec::new();
    for _ in 0..SCAN_PAGES {
        let page = store::read_feed(host, room_id, after, Some(PAGE)).await?;
        let count = page.len();
        for entry in page {
            after = advance(after, &entry)?;
            if entry.is_room_feed() {
                found.push(entry);
                if found.len() == want {
                    return Ok((found, Some(after)));
                }
            }
        }
        if count < PAGE {
            return Ok((found, None));
        }
    }
    Ok((found, Some(after)))
}
