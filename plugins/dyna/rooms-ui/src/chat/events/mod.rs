mod activity;
mod context;
mod post;
mod tools;

use std::collections::BTreeMap;

use dyna_room::handoff::{could_carry_inline, split_marked_input};
use dyna_room::render::{InputPart, InputSender, ParsedInputFrame, parse_input};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::chat::nodes::{self, Action};
use crate::chat::notice;

pub(crate) use self::post::PostPlace;
use self::tools::{arg_str, is_ok, tool_call, tool_name};

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct ToolResult {
    #[serde(default)]
    pub(super) ok: Option<bool>,
    #[serde(default)]
    pub(super) summary: String,
    #[serde(default)]
    pub(super) output: String,
    #[serde(default)]
    pub(super) file_path: Option<String>,
    #[serde(default)]
    pub(super) additions: u32,
    #[serde(default)]
    pub(super) deletions: u32,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    backend_used: String,
    #[serde(default)]
    files_modified: Vec<String>,
}

pub(crate) fn is_handoff_candidate(event: &SessionEvent) -> bool {
    event.kind == "user_message"
        && event
            .payload
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(could_carry_inline)
}

pub(crate) fn build(
    events: &[SessionEvent],
    marks: &BTreeMap<u64, usize>,
    place: &PostPlace<'_>,
) -> Vec<UiNode> {
    let results = collect_results(events);
    let mut seen_calls = std::collections::HashSet::<String>::new();
    let mut nodes: Vec<UiNode> = Vec::new();
    let mut turn_items: Vec<UiNode> = Vec::new();
    let mut pending_tools: Vec<&SessionEvent> = Vec::new();
    for (idx, event) in events.iter().enumerate() {
        if event.kind == "tool_call" {
            let call_id = event
                .payload
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if call_id.is_empty() || seen_calls.insert(call_id.to_owned()) {
                pending_tools.push(event);
            }
            continue;
        }
        if event.kind == "tool_result" {
            continue;
        }
        flush_tool_run(&mut pending_tools, &results, place, &mut turn_items);
        match event.kind.as_str() {
            "user_message" => {
                flush_assistant_turn(&mut turn_items, &mut nodes);
                if let Some(node) =
                    user_message(place.session_id, event, marks.get(&event.seq).copied())
                {
                    nodes.push(node);
                }
            }
            "assistant_message" => {
                let show_actions = !next_in_same_turn(&events[idx + 1..]);
                turn_items.push(assistant_message(event, show_actions));
            }
            "activity" => {
                if let Some(row) = activity::row(event) {
                    turn_items.push(row);
                }
            }
            "context_message" => {
                if let Some(row) = context::context_message(place.session_id, event) {
                    turn_items.push(row);
                }
            }
            "compacted" => turn_items.push(context::compacted()),
            "cancelled" => turn_items.push(cancelled_note()),
            "error" => turn_items.push(error_note(event)),
            _ => {}
        }
    }
    flush_tool_run(&mut pending_tools, &results, place, &mut turn_items);
    flush_assistant_turn(&mut turn_items, &mut nodes);
    nodes
}

fn next_in_same_turn(rest: &[SessionEvent]) -> bool {
    for event in rest {
        match event.kind.as_str() {
            "tool_result" => continue,
            "user_message" => return false,
            "tool_call" | "assistant_message" | "cancelled" | "error" => return true,
            _ => continue,
        }
    }
    false
}

pub(crate) fn flush_assistant_turn(turn_items: &mut Vec<UiNode>, out: &mut Vec<UiNode>) {
    if turn_items.is_empty() {
        return;
    }
    let items = std::mem::take(turn_items);
    out.push(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(6),
            ..NodeStyle::default()
        },
        items,
    ));
}

fn flush_tool_run(
    pending: &mut Vec<&SessionEvent>,
    results: &BTreeMap<String, ToolResult>,
    place: &PostPlace<'_>,
    out: &mut Vec<UiNode>,
) {
    let mut calls = Vec::new();
    for event in std::mem::take(pending) {
        if tool_name(event) == "post" {
            tool_rows(std::mem::take(&mut calls), results, out);
            out.push(post::sent(event, results.get(event_call_id(event)), place));
        } else {
            calls.push(event);
        }
    }
    tool_rows(calls, results, out);
}

fn tool_rows(
    batch: Vec<&SessionEvent>,
    results: &BTreeMap<String, ToolResult>,
    out: &mut Vec<UiNode>,
) {
    if batch.is_empty() {
        return;
    }
    let mut rows = Vec::new();
    let mut idx = 0;
    while idx < batch.len() {
        if is_file_rw(batch[idx]) {
            let start = idx;
            while idx < batch.len() && is_file_rw(batch[idx]) {
                idx += 1;
            }
            let slice = &batch[start..idx];
            if slice.len() > 1 {
                rows.push(file_rw_group(slice, results));
            } else {
                rows.push(tool_call(slice[0], results));
            }
        } else {
            rows.push(tool_call(batch[idx], results));
            idx += 1;
        }
    }
    let first_seq = batch.first().map_or(0, |event| event.seq);
    out.push(nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            hover_group: Some(format!("tool-run-{first_seq}")),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        rows,
    ));
}

fn is_file_rw(event: &SessionEvent) -> bool {
    matches!(
        tool_name(event).as_str(),
        "read_file" | "write_file" | "edit_file"
    )
}

#[derive(Default)]
struct RwGroupStats {
    reads: usize,
    writes: usize,
    adds: u32,
    dels: u32,
    running: bool,
    failed: bool,
    names: Vec<String>,
}

impl RwGroupStats {
    fn collect(group: &[&SessionEvent], results: &BTreeMap<String, ToolResult>) -> Self {
        let mut stats = Self::default();
        for event in group {
            stats.record(event, results);
        }
        stats
    }

    fn record(&mut self, event: &SessionEvent, results: &BTreeMap<String, ToolResult>) {
        if tool_name(event) == "read_file" {
            self.reads += 1;
        } else {
            self.writes += 1;
        }
        let result = results.get(event_call_id(event));
        match result {
            None => self.running = true,
            Some(item) => {
                if !is_ok(item) {
                    self.failed = true;
                }
                self.adds = self.adds.saturating_add(item.additions);
                self.dels = self.dels.saturating_add(item.deletions);
            }
        }
        if let Some(path) =
            arg_str(event, "path").or_else(|| result.and_then(|item| item.file_path.as_deref()))
        {
            let short = path.rsplit('/').next().unwrap_or(path).to_owned();
            if !self.names.contains(&short) {
                self.names.push(short);
            }
        }
    }
}

fn file_rw_group(group: &[&SessionEvent], results: &BTreeMap<String, ToolResult>) -> UiNode {
    let stats = RwGroupStats::collect(group, results);
    let first_id = group.first().map_or("group", |e| event_call_id(e));
    let children = group.iter().map(|e| tool_call(e, results)).collect();
    let icon = if stats.writes > 0 {
        "file-pen-line"
    } else {
        "eye"
    };
    let subtitle = (!stats.names.is_empty()).then(|| summarize_names(&stats.names));
    let tone = if stats.failed {
        UiTone::Danger
    } else {
        UiTone::Default
    };
    UiNode::Collapsible {
        id: format!("tool-rw-group-{first_id}"),
        title: file_rw_group_title(stats.reads, stats.writes),
        subtitle,
        trailing: Some(file_rw_group_trailing(&stats)),
        icon: Some(icon.to_owned()),
        tone,
        default_open: false,
        live: false,
        children,
    }
}

fn event_call_id(event: &SessionEvent) -> &str {
    event
        .payload
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn file_rw_group_title(reads: usize, writes: usize) -> String {
    match (reads, writes) {
        (r, 0) => format!("Read {r} files"),
        (0, w) => format!("Updated {w} files"),
        (r, w) => {
            let w_label = if w == 1 {
                "1 write"
            } else {
                &format!("{w} writes")
            };
            let r_label = if r == 1 {
                "1 read"
            } else {
                &format!("{r} reads")
            };
            format!("{w_label}, {r_label}")
        }
    }
}

fn summarize_names(names: &[String]) -> String {
    if names.len() <= 3 {
        return names.join(", ");
    }
    let head = names[..3].join(", ");
    format!("{head} +{}", names.len() - 3)
}

fn file_rw_group_trailing(stats: &RwGroupStats) -> String {
    if stats.running {
        return "running".to_owned();
    }
    if stats.failed {
        return "failed".to_owned();
    }
    if stats.writes > 0 && stats.adds + stats.dels > 0 {
        return format!("+{} -{}", stats.adds, stats.dels);
    }
    "ok".to_owned()
}

fn collect_results(events: &[SessionEvent]) -> BTreeMap<String, ToolResult> {
    events
        .iter()
        .filter(|event| event.kind == "tool_result")
        .filter_map(|event| {
            let call_id = event.payload.get("call_id").and_then(Value::as_str)?;
            let result = event.payload.get("result")?;
            let parsed = ToolResult::deserialize(result).ok()?;
            Some((call_id.to_owned(), parsed))
        })
        .collect()
}

fn content(payload: &Value) -> String {
    payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn user_images(payload: &Value) -> Vec<ImageAttachment> {
    payload
        .get("images")
        .and_then(|value| Vec::<ImageAttachment>::deserialize(value).ok())
        .unwrap_or_default()
}

pub(crate) fn format_user_display_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel_start) = text[cursor..].find("[Image:") else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + rel_start;
        let Some(rel_end) = text[start..].find(']') else {
            out.push_str(&text[cursor..]);
            break;
        };
        let end = start + rel_end + 1;
        out.push_str(&text[cursor..start]);
        let token = &text[start..end];
        if let Some(name) = mention_display_name(token) {
            out.push('[');
            out.push_str(name);
            out.push(']');
        } else {
            out.push_str(token);
        }
        cursor = end;
    }
    out
}

fn mention_display_name(token: &str) -> Option<&str> {
    let inner = token.strip_prefix("[Image:")?.strip_suffix(']')?;
    let (name_part, _ref_part) = inner.rsplit_once("; ref=")?;
    let name = name_part.trim();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn user_message(
    session_id: &str,
    event: &SessionEvent,
    prefix_bytes: Option<usize>,
) -> Option<UiNode> {
    let images = user_images(&event.payload);
    let raw = content(&event.payload);
    let (handoff, input) = match prefix_bytes.and_then(|bytes| split_marked_input(&raw, bytes)) {
        Some((prefix, rest)) => (Some(prefix), rest),
        None => (None, raw.as_str()),
    };
    let mut items = Vec::new();
    if let Some(prefix) = handoff {
        items.push(handoff_disclosure(event.seq, prefix));
    }
    items.extend(render_input_parts(session_id, event.seq, input, images));
    match items.len() {
        0 => None,
        1 => items.into_iter().next(),
        _ => Some(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(8),
                ..NodeStyle::default()
            },
            items,
        )),
    }
}

fn render_input_parts(
    session_id: &str,
    seq: u64,
    input: &str,
    images: Vec<ImageAttachment>,
) -> Vec<UiNode> {
    let parts = parse_input(input);
    if let [part] = parts.as_slice()
        && !is_engine_part(part)
    {
        return vec![user_bubble(&seq.to_string(), part.body, images, None)];
    }
    let mut out = Vec::with_capacity(parts.len() + usize::from(!images.is_empty()));
    for (idx, part) in parts.iter().enumerate() {
        if is_engine_part(part) {
            let id = format!("session-notice-{session_id}-{seq}-{idx}");
            out.push(notice::engine_notice(id, None, part.body));
        } else {
            out.push(user_bubble(
                &format!("{seq}-{idx}"),
                part.body,
                Vec::new(),
                None,
            ));
        }
    }
    if !images.is_empty() {
        let key = if out.is_empty() {
            seq.to_string()
        } else {
            format!("{seq}-images")
        };
        out.push(user_bubble(&key, "", images, None));
    }
    out
}

fn is_engine_part(part: &InputPart<'_>) -> bool {
    matches!(
        part.frame,
        Some(ParsedInputFrame {
            sender: InputSender::Engine,
            ..
        })
    )
}

fn handoff_disclosure(seq: u64, prefix: &str) -> UiNode {
    let disclosure = UiNode::Collapsible {
        id: format!("handoff-context-{seq}"),
        title: "Context handoff".to_owned(),
        subtitle: None,
        trailing: None,
        icon: Some("layers".to_owned()),
        tone: UiTone::Default,
        default_open: false,
        live: false,
        children: vec![nodes::post_body(
            format!("handoff-context-body-{seq}"),
            prefix,
        )],
    };
    let Some(summary) = handoff_subtitle(prefix) else {
        return disclosure;
    };
    let spacer = nodes::boxed(
        NodeStyle {
            width: Some(44),
            ..NodeStyle::default()
        },
        Vec::new(),
    );
    let summary_row = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            padding_x: Some(8),
            ..NodeStyle::default()
        },
        vec![spacer, nodes::text(summary, TextSize::Xs, UiTone::Muted)],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            ..NodeStyle::default()
        },
        vec![disclosure, summary_row],
    )
}

fn handoff_subtitle(prefix: &str) -> Option<String> {
    let mut reason = None;
    let mut included = None;
    for line in prefix
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .take(4)
        .skip(1)
    {
        if reason.is_none()
            && let Some(text) = line.strip_prefix("Reason: ")
        {
            let trimmed = text.trim().trim_end_matches('.');
            if !trimmed.is_empty() {
                reason = Some(trimmed);
            }
        } else if included.is_none() {
            included = parse_handoff_counts(line);
        }
    }
    match (reason, included) {
        (Some(reason), Some(included)) => Some(format!("{reason} · {included}")),
        (Some(reason), None) => Some(reason.to_owned()),
        (None, Some(included)) => Some(included),
        (None, None) => None,
    }
}

fn parse_handoff_counts(line: &str) -> Option<String> {
    let rest = line.strip_prefix("Selected ")?;
    let (selected, rest) = rest.split_once(" intact ")?;
    let selected: usize = selected.parse().ok()?;
    let rest = rest
        .strip_prefix("items; omitted ")
        .or_else(|| rest.strip_prefix("item; omitted "))?;
    let (omitted, tail) = rest.split_once(' ')?;
    if !tail.starts_with("items.") && !tail.starts_with("item.") {
        return None;
    }
    let omitted: usize = omitted.parse().ok()?;
    let total = selected.checked_add(omitted)?;
    if total == 0 {
        return None;
    }
    let noun = if total == 1 { "item" } else { "items" };
    if omitted == 0 {
        Some(format!("{selected} earlier {noun} included"))
    } else {
        Some(format!("{selected} of {total} earlier {noun} included"))
    }
}

pub(crate) fn user_bubble(
    key: &str,
    raw_text: &str,
    images: Vec<ImageAttachment>,
    note: Option<UiNode>,
) -> UiNode {
    let group_id = format!("msg-{key}");
    let display_text = format_user_display_text(raw_text);
    let mut bubble_children = Vec::new();
    if !images.is_empty() {
        bubble_children.push(UiNode::ImageGallery {
            id: format!("user-imgs-{key}"),
            images,
            thumb_size: Some(72),
        });
    }
    if !display_text.trim().is_empty() {
        bubble_children.push(nodes::post_body(format!("user-{key}"), &display_text));
    }
    let bubble = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(8),
            max_width: Some(560),
            padding_x: Some(14),
            padding_y: Some(10),
            radius: Some(16),
            bg: Some(SurfaceBg::UserBubble),
            ..NodeStyle::default()
        },
        bubble_children,
    );
    let actions = user_hover_actions(key, &display_text, &group_id);
    let mut children = vec![end_aligned(vec![bubble])];
    children.extend(note.map(|note| end_aligned(vec![note])));
    children.push(actions);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            hover_group: Some(group_id),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn end_aligned(children: Vec<UiNode>) -> UiNode {
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::End),
            ..NodeStyle::default()
        },
        children,
    )
}

pub(crate) fn assistant_message(event: &SessionEvent, show_actions: bool) -> UiNode {
    let group_id = format!("msg-{}", event.seq);
    let text = content(&event.payload);
    let markdown = UiNode::Markdown {
        id: format!("assistant-{}", event.seq),
        content: text.clone(),
        stream_smooth: false,
    };
    let mut children = vec![markdown];
    if show_actions {
        children.push(assistant_hover_actions(event.seq, &text, &group_id));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            hover_group: Some(group_id),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        children,
    )
}

fn user_hover_actions(key: &str, text: &str, group_id: &str) -> UiNode {
    let copy = Action::new(&format!("msg-copy-{key}"), "client.clipboard", "copy")
        .icon("copy")
        .tooltip("Copy message")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": text }))
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::End),
            align: Some(Align::Center),
            padding_x: Some(4),
            gap: Some(4),
            reveal_on_hover_group: Some(group_id.to_owned()),
            ..NodeStyle::default()
        },
        vec![copy],
    )
}

fn assistant_hover_actions(seq: u64, text: &str, group_id: &str) -> UiNode {
    let copy = Action::new(&format!("msg-copy-{seq}"), "client.clipboard", "copy")
        .icon("copy")
        .tooltip("Copy")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": text }))
        .build();
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::Start),
            align: Some(Align::Center),
            gap: Some(4),
            reveal_on_hover_group: Some(group_id.to_owned()),
            ..NodeStyle::default()
        },
        vec![copy],
    )
}

fn cancelled_note() -> UiNode {
    nodes::text("Stopped.", TextSize::Xs, UiTone::Muted)
}

fn error_note(event: &SessionEvent) -> UiNode {
    error_card(&content(&event.payload))
}

pub(crate) fn error_card(message: &str) -> UiNode {
    UiNode::Card {
        title: Some("Request failed".to_owned()),
        tone: UiTone::Danger,
        children: vec![nodes::text(message, TextSize::Sm, UiTone::Danger)],
    }
}

pub(crate) fn last_error_message(events: &[SessionEvent]) -> Option<String> {
    let last = events.last()?;
    (last.kind == "error").then(|| content(&last.payload))
}
