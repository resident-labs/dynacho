use std::borrow::Cow;
use std::num::NonZeroU64;

use dyna_handoff::HistoryKind;
use dyna_room::handoff::split_marked_input;
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes, SessionEvent};
use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::feed_history::{self, Mode};
use crate::host::{Host, HostError, call_json};
use crate::tools::ok_tool;

const SOURCE_PAGE: usize = 64;
const RESPONSE_CAP: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Read,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Session,
    RoomFeed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryArgs {
    action: Action,
    after_seq: Option<u64>,
    seq: Option<u64>,
    offset: Option<usize>,
    #[serde(default)]
    source: Option<Source>,
    #[serde(default)]
    mode: Option<Mode>,
    #[serde(default)]
    limit: Option<usize>,
}

fn invalid_args() -> HostError {
    HostError::new(
        "invalid_history_args",
        r#"Send {"action":"list","after_seq":0,"seq":null,"offset":null} to list history, or {"action":"read","after_seq":null,"seq":1,"offset":0} to read an item. Use a positive seq from the list, and 0 or next_offset to read its text."#,
    )
}

pub(crate) fn visible_kind(event: &SessionEvent) -> Option<HistoryKind> {
    Some(match event.kind.as_str() {
        "user_message" => HistoryKind::UserMessage,
        "assistant_message" => HistoryKind::AssistantMessage,
        "tool_call" => HistoryKind::ToolCall,
        "tool_result" => HistoryKind::ToolResult,
        "error" => HistoryKind::Error,
        "cancelled" => HistoryKind::Cancelled,
        _ => return None,
    })
}

fn raw_text(kind: HistoryKind, payload: &Value) -> Cow<'_, str> {
    match kind {
        HistoryKind::UserMessage | HistoryKind::AssistantMessage | HistoryKind::Error => {
            Cow::Borrowed(payload["content"].as_str().unwrap_or_default())
        }
        HistoryKind::Cancelled => Cow::Borrowed("Stopped."),
        HistoryKind::ToolCall => Cow::Owned(
            json!({"name": payload["name"], "arguments": payload["arguments"]}).to_string(),
        ),
        HistoryKind::ToolResult => {
            let result = &payload["result"];
            if let Some(output) = result["output"].as_str().filter(|text| !text.is_empty()) {
                return Cow::Borrowed(output);
            }
            let stdout = result["stdout"].as_str().unwrap_or_default();
            let stderr = result["stderr"].as_str().unwrap_or_default();
            match (stdout, stderr) {
                ("", "") => Cow::Borrowed(result["summary"].as_str().unwrap_or_default()),
                _ => Cow::Owned(format!("stdout:\n{stdout}\n\nstderr:\n{stderr}")),
            }
        }
        HistoryKind::Handoff | HistoryKind::ContextMessage => Cow::Borrowed(""),
    }
}

fn invalid_feed_args() -> HostError {
    HostError::new(
        "invalid_history_args",
        r#"Send {"action":"read","source":"room_feed","mode":"around","seq":10,"limit":10,"after_seq":null,"offset":null} to read your room's public feed. mode is seq (one post, offset pages its text), before, after or around; seq is the anchor. List is not supported for the feed."#,
    )
}

fn feed_request(args: &HistoryArgs) -> Result<feed_history::Request, HostError> {
    let mode = args.mode.unwrap_or_default();
    let seq = match (mode, args.seq) {
        (Mode::After, seq) => seq.unwrap_or(0),
        (_, seq) => seq.filter(|seq| *seq > 0).ok_or_else(invalid_feed_args)?,
    };
    if !matches!(args.action, Action::Read) {
        return Err(invalid_feed_args());
    }
    Ok(feed_history::Request {
        mode,
        seq,
        limit: args.limit,
        offset: args.offset.unwrap_or(0),
    })
}

pub(crate) async fn read<H: Host + ?Sized>(
    host: &H,
    target: (&str, &str),
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let (room_id, session_id) = target;
    let args: HistoryArgs = serde_json::from_value(arguments).map_err(|_| invalid_args())?;
    if matches!(args.source, Some(Source::RoomFeed)) {
        return feed_history::read(host, room_id, feed_request(&args)?).await;
    }
    if args.mode.is_some() || args.limit.is_some() {
        return Err(invalid_args());
    }
    match args.action {
        Action::List => {
            let events =
                read_page(host, session_id, args.after_seq.unwrap_or(0), SOURCE_PAGE).await?;
            list(&events)
        }
        Action::Read => {
            let seq = args
                .seq
                .and_then(NonZeroU64::new)
                .ok_or_else(invalid_args)?;
            exact(host, session_id, seq, args.offset.unwrap_or(0)).await
        }
    }
}

pub(crate) async fn read_page<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_seq: u64,
    limit: usize,
) -> Result<Vec<SessionEvent>, HostError> {
    let req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq,
        limit: Some(limit),
    };
    let page: GetEventsRes = call_json(host, services::SESSION, "get_events", &req).await?;
    let mut cursor = after_seq;
    for event in &page.events {
        if event.seq <= cursor {
            return Err(HostError::new(
                "history_cursor",
                "session log page did not advance",
            ));
        }
        cursor = event.seq;
    }
    Ok(page.events)
}

pub(crate) async fn read_all_after<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    mut after_seq: u64,
) -> Result<Vec<SessionEvent>, HostError> {
    let mut events = Vec::new();
    loop {
        let page = read_page(host, session_id, after_seq, SOURCE_PAGE).await?;
        let Some(last) = page.last() else {
            return Ok(events);
        };
        after_seq = last.seq;
        events.extend(page);
    }
}

fn list(events: &[SessionEvent]) -> Result<InvokeToolRes, HostError> {
    let next_after_seq = events
        .last()
        .filter(|_| events.len() == SOURCE_PAGE)
        .map(|event| event.seq);
    let items: Vec<_> = events
        .iter()
        .filter_map(|event| {
            visible_kind(event).map(|_| json!({"seq": event.seq, "kind": event.kind}))
        })
        .collect();
    bounded(ok_tool(
        "history page",
        json!({"items": items, "next_after_seq": next_after_seq}).to_string(),
    ))
}

async fn exact<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    seq: NonZeroU64,
    offset: usize,
) -> Result<InvokeToolRes, HostError> {
    let seq = seq.get();
    let events = read_page(host, session_id, seq - 1, 1).await?;
    let Some((event, kind)) = events
        .first()
        .filter(|event| event.seq == seq)
        .and_then(|event| visible_kind(event).map(|kind| (event, kind)))
    else {
        return Err(HostError::new(
            "history_not_found",
            "no visible history item at that sequence",
        ));
    };
    let text = visible_text(host, session_id, event, kind).await?;
    paged_text(
        &text,
        offset,
        "history item",
        |chunk, next_offset| json!({"seq": seq, "kind": event.kind, "text": chunk, "next_offset": next_offset}),
    )
}

pub(crate) fn paged_text(
    text: &str,
    offset: usize,
    summary: &str,
    item: impl Fn(&str, Option<usize>) -> Value,
) -> Result<InvokeToolRes, HostError> {
    let Some(remaining) = text.get(offset..) else {
        return Err(HostError::new(
            "invalid_offset",
            "Use offset 0 to start the item or pass next_offset from its previous chunk. Offset must be a UTF-8 byte boundary within the item.",
        ));
    };
    let render = |end| {
        let next_offset = (end < remaining.len()).then_some(offset + end);
        ok_tool(summary, item(&remaining[..end], next_offset).to_string())
    };
    let end = remaining.floor_char_boundary(RESPONSE_CAP.min(remaining.len()));
    let candidate = render(end);
    if fits(&candidate)? {
        return Ok(candidate);
    }
    let mut low = 0;
    let mut high = end;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(&render(remaining.floor_char_boundary(mid)))? {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let end = remaining.floor_char_boundary(low);
    if end == 0 && !remaining.is_empty() {
        return Err(HostError::new(
            "history_size",
            "history response exceeds the byte limit",
        ));
    }
    bounded(render(end))
}

pub(crate) async fn visible_text<'a, H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    event: &'a SessionEvent,
    kind: HistoryKind,
) -> Result<Cow<'a, str>, HostError> {
    if kind != HistoryKind::UserMessage {
        return Ok(raw_text(kind, &event.payload));
    }
    let content = event.payload["content"].as_str().unwrap_or_default();
    let mark = crate::handoff_log::mark_for_input(host, session_id, event.seq, content).await?;
    match mark {
        Some(bytes) => split_marked_input(content, bytes)
            .map(|(_, input)| Cow::Borrowed(input))
            .ok_or_else(|| HostError::new("invalid_handoff_mark", "invalid handoff text span")),
        None => Ok(Cow::Borrowed(content)),
    }
}

pub(crate) fn fits(response: &InvokeToolRes) -> Result<bool, HostError> {
    let bytes = serde_json::to_vec(response)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    Ok(bytes.len() <= RESPONSE_CAP)
}

fn bounded(response: InvokeToolRes) -> Result<InvokeToolRes, HostError> {
    if fits(&response)? {
        Ok(response)
    } else {
        Err(HostError::new(
            "history_size",
            "history response exceeds the byte limit",
        ))
    }
}
