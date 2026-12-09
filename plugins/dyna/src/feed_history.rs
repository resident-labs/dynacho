use dyna_room::types::Principal;
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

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
const ID_CAP: usize = 128;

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

fn prefix(text: &str, cap: usize) -> &str {
    &text[..text.floor_char_boundary(cap.min(text.len()))]
}

fn item(entry: &FeedEntry, text: &str) -> Value {
    let from = match &entry.from {
        Principal::Owner => "owner",
        Principal::Engine => "engine",
        Principal::Service { name } => name,
        Principal::Session { session } => session,
    };
    json!({
        "seq": entry.seq,
        "created_at_ms": entry.created_at_ms,
        "id": prefix(&entry.id, ID_CAP),
        "from": prefix(from, ID_CAP),
        "text": text,
    })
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
    if matches!(req.mode, Mode::Seq) {
        return exact(host, room_id, &req).await;
    }
    if req.offset != 0 {
        return Err(HostError::new(
            "invalid_offset",
            "offset applies only to mode seq",
        ));
    }
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT);
    let (want_before, want_after) = match req.mode {
        Mode::Before => (limit, 0),
        Mode::After => (0, limit),
        _ => (limit / 2, limit - limit / 2 - 1),
    };
    let seq = req.seq;
    let anchor = if matches!(req.mode, Mode::Around) {
        entry_at(host, room_id, seq).await?
    } else {
        None
    };
    let (before, prev) = if matches!(req.mode, Mode::After) {
        (Vec::new(), None)
    } else {
        scan_before(host, room_id, seq, want_before).await?
    };
    let (after, next) = if matches!(req.mode, Mode::Before) {
        (Vec::new(), None)
    } else {
        scan_after(host, room_id, seq, want_after).await?
    };
    admit(seq, anchor.as_ref(), (&before, prev), (&after, next))
}

fn admit(
    seq: u64,
    anchor: Option<&FeedEntry>,
    (before, prev): (&[FeedEntry], Option<u64>),
    (after, next): (&[FeedEntry], Option<u64>),
) -> Result<InvokeToolRes, HostError> {
    let render = |left: usize, right: usize| {
        let items: Vec<_> = before[left..]
            .iter()
            .chain(anchor)
            .chain(&after[..right])
            .map(|entry| item(entry, prefix(&entry.post.text, ITEM_TEXT_CAP)))
            .collect();
        let prev = if left == 0 {
            prev
        } else {
            Some(before.get(left).map_or(seq, |entry| entry.seq))
        };
        let next = if right == after.len() {
            next
        } else {
            Some(right.checked_sub(1).map_or(seq, |i| after[i].seq))
        };
        let body = json!({"items": items, "prev_before_seq": prev, "next_after_seq": next});
        ok_tool("room feed page", body.to_string())
    };
    let (mut left, mut right) = (before.len(), 0);
    let mut response = render(left, right);
    while left > 0 || right < after.len() {
        let take_before = match (left.checked_sub(1), after.get(right)) {
            (Some(i), Some(entry)) => seq - before[i].seq <= entry.seq - seq,
            (Some(_), None) => true,
            (None, _) => false,
        };
        let (l, r) = if take_before {
            (left - 1, right)
        } else {
            (left, right + 1)
        };
        let candidate = render(l, r);
        if !history::fits(&candidate)? {
            break;
        }
        (left, right) = (l, r);
        response = candidate;
    }
    Ok(response)
}

async fn exact<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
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
            let mut item = item(&entry, chunk);
            item["next_offset"] = json!(next);
            item
        },
    )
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
    if !store::read_feed(host, room_id, high, Some(1))
        .await?
        .is_empty()
    {
        return Ok(anchor);
    }
    let mut low = 0;
    while low < high {
        let mid = low + (high - low) / 2;
        if store::read_feed(host, room_id, mid, Some(1))
            .await?
            .is_empty()
        {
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
