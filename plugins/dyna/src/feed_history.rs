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
const NAME_CAP: usize = 128;
const MAX_MENTIONS: usize = 16;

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

#[derive(Clone, Copy)]
enum Detail {
    Full,
    Minimal,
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

    fn meta(&self, entry: &FeedEntry, detail: Detail) -> Map<String, Value> {
        let mut cut = entry.post.mentions.len() > MAX_MENTIONS;
        let mut bound = |text: &str| {
            let end = text.floor_char_boundary(NAME_CAP.min(text.len()));
            cut |= end < text.len();
            text[..end].to_owned()
        };
        let id = bound(&entry.id);
        let mut map = Map::new();
        map.insert("seq".to_owned(), json!(entry.seq));
        map.insert("id".to_owned(), json!(id));
        map.insert("created_at_ms".to_owned(), json!(entry.created_at_ms));
        if matches!(detail, Detail::Full) {
            let mentions: Vec<String> = entry
                .post
                .mentions
                .iter()
                .take(MAX_MENTIONS)
                .map(|mention| bound(&self.principal(mention)))
                .collect();
            let source = entry.post.source.as_ref().map(
                |src| json!({"room": bound(&src.room_name), "session": bound(&src.session_name)}),
            );
            map.insert(
                "from".to_owned(),
                json!(bound(&self.principal(&entry.from))),
            );
            map.insert("mentions".to_owned(), json!(mentions));
            map.insert("source".to_owned(), json!(source));
        } else {
            cut = true;
        }
        if cut {
            map.insert("meta_truncated".to_owned(), json!(true));
        }
        map
    }

    fn summary(&self, entry: &FeedEntry, detail: Detail) -> Value {
        let text = entry.post.text.as_str();
        let end = text.floor_char_boundary(ITEM_TEXT_CAP.min(text.len()));
        let mut item = self.meta(entry, detail);
        item.insert("text".to_owned(), json!(&text[..end]));
        item.insert("truncated".to_owned(), json!(end < text.len()));
        Value::Object(item)
    }
}

#[derive(Clone)]
struct Window {
    seq: u64,
    before: Vec<FeedEntry>,
    anchor: Option<FeedEntry>,
    after: Vec<FeedEntry>,
    prev: Option<u64>,
    next: Option<u64>,
}

impl Window {
    fn render(&self, names: &Names, detail: Detail) -> InvokeToolRes {
        let items: Vec<Value> = self
            .before
            .iter()
            .chain(&self.anchor)
            .chain(&self.after)
            .map(|entry| names.summary(entry, detail))
            .collect();
        let body = json!({
            "items": items, "prev_before_seq": self.prev, "next_after_seq": self.next
        });
        ok_tool("room feed page", body.to_string())
    }

    fn trim(&mut self) -> bool {
        let total = self.before.len() + self.anchor.iter().len() + self.after.len();
        if total <= 1 {
            return false;
        }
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
    if req
        .limit
        .is_some_and(|limit| limit == 0 || limit > MAX_LIMIT)
    {
        return Err(HostError::new(
            "invalid_history_args",
            format!("limit must be between 1 and {MAX_LIMIT}"),
        ));
    }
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
    let window = window(host, room_id, &req, limit).await?;
    for detail in [Detail::Full, Detail::Minimal] {
        if let Some(response) = fit(window.clone(), &names, detail)? {
            return Ok(response);
        }
    }
    Err(HostError::new(
        "history_size",
        "history response exceeds the byte limit",
    ))
}

fn fit(
    mut window: Window,
    names: &Names,
    detail: Detail,
) -> Result<Option<InvokeToolRes>, HostError> {
    loop {
        let response = window.render(names, detail);
        if history::fits(&response)? {
            return Ok(Some(response));
        }
        if !window.trim() {
            return Ok(None);
        }
    }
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
    let page = |detail| {
        history::paged_text(
            &entry.post.text,
            req.offset,
            "room feed post",
            |chunk, next| {
                let mut item = names.meta(&entry, detail);
                item.insert("text".to_owned(), json!(chunk));
                item.insert("next_offset".to_owned(), json!(next));
                Value::Object(item)
            },
        )
    };
    match page(Detail::Full) {
        Err(error) if error.code == "history_size" => page(Detail::Minimal),
        other => other,
    }
}

async fn room_names<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<Names, HostError> {
    let tree = store::get_stored_tree(host, room_id).await?;
    Ok(Names(
        tree.map(|tree| {
            tree.sessions
                .into_values()
                .map(|session| (session.id, session.name))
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
    while after < upper.saturating_sub(1) {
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
            break;
        }
    }
    Ok(out)
}

async fn backward_start<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    anchor: u64,
) -> Result<u64, HostError> {
    if anchor <= 1 {
        return Ok(anchor);
    }
    let mut high = anchor - 1;
    if !store::read_feed(host, room_id, high, Some(1)).await?.is_empty() {
        return Ok(anchor);
    }
    let mut low = 0;
    while low < high {
        let mid = low + (high - low) / 2;
        if store::read_feed(host, room_id, mid, Some(1)).await?.is_empty() {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    Ok(low + 1)
}

async fn scan_before<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    anchor: u64,
    want: usize,
) -> Result<(Vec<FeedEntry>, Option<u64>), HostError> {
    if want == 0 {
        return Ok((Vec::new(), (anchor > 1).then_some(anchor)));
    }
    let mut upper = backward_start(host, room_id, anchor).await?;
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
