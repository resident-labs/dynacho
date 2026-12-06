mod activity;
mod context;
mod incoming;
mod post;
mod subcall;
mod tools;
mod work;

use std::collections::BTreeMap;

use dyna_room::handoff::{could_carry_inline, split_marked_input};
use dyna_room::input_provenance::{InputOrigin, InputProvenance, InputSpan};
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
use self::work::{WorkContext, WorkEntry, WorkEvent};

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
    #[serde(default)]
    pub(super) images: Vec<ImageAttachment>,
    #[serde(skip)]
    pub(super) mcp_started_at_ms: Option<u64>,
    #[serde(skip)]
    pub(super) mcp_finished_at_ms: Option<u64>,
    #[serde(skip)]
    pub(super) boxed_run_id: Option<String>,
}

enum UserPart {
    Work(WorkEvent),
    Boundary(UiNode),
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
    provenance: &BTreeMap<u64, InputProvenance>,
    place: &PostPlace<'_>,
    keep_trailing_open: bool,
) -> Vec<UiNode> {
    let mut builder = TranscriptBuilder::new(events, place);
    for (idx, event) in events.iter().enumerate() {
        builder.push(
            event,
            &events[idx + 1..],
            marks.get(&event.seq).copied(),
            provenance.get(&event.seq),
        );
    }
    builder.finish(keep_trailing_open)
}

struct TranscriptBuilder<'a> {
    results: BTreeMap<String, ToolResult>,
    subcalls: BTreeMap<String, Vec<dyna_session_contracts::BoxedSubcallRecord>>,
    place: &'a PostPlace<'a>,
    seen_calls: std::collections::HashSet<String>,
    nodes: Vec<UiNode>,
    turn_items: Vec<UiNode>,
    pending_work: Vec<WorkEntry<'a>>,
    pending_has_tools: bool,
}

impl<'a> TranscriptBuilder<'a> {
    fn new(events: &[SessionEvent], place: &'a PostPlace<'a>) -> Self {
        let results = collect_results(events);
        let subcalls = subcall::collect(events, &results);
        Self {
            results,
            subcalls,
            place,
            seen_calls: std::collections::HashSet::new(),
            nodes: Vec::new(),
            turn_items: Vec::new(),
            pending_work: Vec::new(),
            pending_has_tools: false,
        }
    }

    fn flush_work(&mut self, keep_open: bool) {
        self.pending_has_tools = false;
        let ctx = WorkContext {
            results: &self.results,
            subcalls: &self.subcalls,
        };
        work::flush_run(
            &mut self.pending_work,
            &ctx,
            self.place.session_id,
            keep_open,
            &mut self.turn_items,
        );
    }

    fn push_boundary(&mut self, node: UiNode) {
        self.flush_work(false);
        self.turn_items.push(node);
    }

    fn push(
        &mut self,
        event: &'a SessionEvent,
        rest: &[SessionEvent],
        prefix_bytes: Option<usize>,
        provenance: Option<&InputProvenance>,
    ) {
        match event.kind.as_str() {
            "tool_call" => self.push_tool_call(event),
            "tool_result" => {}
            "user_message" => {
                if self.pending_has_tools {
                    self.flush_work(false);
                }
                self.emit_user_message(event, prefix_bytes, provenance);
            }
            "assistant_message" => {
                self.push_boundary(assistant_message(event, !next_in_same_turn(rest)));
            }
            "activity" => {
                if let Some((title, node)) = activity::row(event) {
                    self.pending_work.push(WorkEntry::Event(Box::new(WorkEvent {
                        seq: event.seq,
                        part: None,
                        title,
                        node,
                    })));
                }
            }
            dyna_session_contracts::EVENT_BOXED_SUBCALL => {}
            "context_message" => {
                if let Some((title, node)) = context::context_message(self.place.session_id, event)
                {
                    self.pending_work.push(WorkEntry::Event(Box::new(WorkEvent {
                        seq: event.seq,
                        part: None,
                        title,
                        node,
                    })));
                }
            }
            "compacted" => self.push_boundary(context::compacted()),
            "cancelled" => self.push_boundary(cancelled_note()),
            "error" => self.push_boundary(error_note(event)),
            _ => {}
        }
    }

    fn push_tool_call(&mut self, event: &'a SessionEvent) {
        let call_id = event_call_id(event);
        if !call_id.is_empty() && !self.seen_calls.insert(call_id.to_owned()) {
            return;
        }
        if is_post_tool(&tool_name(event)) {
            let sent = post::sent(event, self.results.get(call_id), self.place);
            self.push_boundary(sent);
        } else {
            self.pending_has_tools = true;
            self.pending_work.push(WorkEntry::Tool(event));
        }
    }

    fn emit_user_message(
        &mut self,
        event: &SessionEvent,
        prefix_bytes: Option<usize>,
        provenance: Option<&InputProvenance>,
    ) {
        let parts = user_message_parts(self.place, event, prefix_bytes, provenance);
        let mut boundary_group: Vec<UiNode> = Vec::new();
        for part in parts {
            match part {
                UserPart::Work(item) => {
                    flush_user_boundaries(&mut boundary_group, &mut self.nodes);
                    self.pending_work.push(WorkEntry::Event(Box::new(item)));
                }
                UserPart::Boundary(node) => {
                    self.flush_work(false);
                    flush_assistant_turn(&mut self.turn_items, &mut self.nodes);
                    boundary_group.push(node);
                }
            }
        }
        flush_user_boundaries(&mut boundary_group, &mut self.nodes);
    }

    fn finish(mut self, keep_trailing_open: bool) -> Vec<UiNode> {
        self.flush_work(keep_trailing_open);
        flush_assistant_turn(&mut self.turn_items, &mut self.nodes);
        self.nodes
    }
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

fn push_tool_rows(
    batch: Vec<&SessionEvent>,
    ctx: &WorkContext<'_>,
    out: &mut Vec<UiNode>,
) {
    let mut idx = 0;
    while idx < batch.len() {
        if is_file_rw(batch[idx]) {
            let start = idx;
            while idx < batch.len() && is_file_rw(batch[idx]) {
                idx += 1;
            }
            let slice = &batch[start..idx];
            if slice.len() > 1 {
                out.push(file_rw_group(slice, ctx.results));
            } else {
                out.push(tool_call(slice[0], ctx.results, None));
            }
        } else {
            let event = batch[idx];
            let subcalls = ctx.subcalls.get(event_call_id(event)).map(Vec::as_slice);
            out.push(tool_call(event, ctx.results, subcalls));
            idx += 1;
        }
    }
}

fn is_post_tool(name: &str) -> bool {
    let name = name.strip_prefix("Run ").unwrap_or(name);
    matches!(
        name,
        "post" | "mcp__sandbox__post" | "mcp_sandbox_post" | "sandbox/post"
    )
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
    let children = group.iter().map(|e| tool_call(e, results, None)).collect();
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

pub(super) fn event_call_id(event: &SessionEvent) -> &str {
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
            let mut parsed = ToolResult::deserialize(result).ok()?;
            parsed.mcp_started_at_ms = event
                .payload
                .get("mcp_started_at_ms")
                .and_then(Value::as_u64);
            parsed.mcp_finished_at_ms = event
                .payload
                .get("mcp_finished_at_ms")
                .and_then(Value::as_u64);
            parsed.boxed_run_id = event
                .payload
                .get("run_id")
                .and_then(Value::as_str)
                .or_else(|| result.get("run_id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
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

fn flush_user_boundaries(items: &mut Vec<UiNode>, nodes: &mut Vec<UiNode>) {
    match items.len() {
        0 => {}
        1 => {
            if let Some(node) = items.pop() {
                nodes.push(node);
            }
        }
        _ => nodes.push(nodes::boxed(
            NodeStyle {
                axis: Axis::Vertical,
                gap: Some(8),
                ..NodeStyle::default()
            },
            std::mem::take(items),
        )),
    }
}

fn user_message_parts(
    place: &PostPlace<'_>,
    event: &SessionEvent,
    prefix_bytes: Option<usize>,
    provenance: Option<&InputProvenance>,
) -> Vec<UserPart> {
    let images = user_images(&event.payload);
    let raw = content(&event.payload);
    let (handoff, input, effective_prefix) =
        match prefix_bytes.and_then(|bytes| split_marked_input(&raw, bytes).map(|s| (bytes, s))) {
            Some((bytes, (prefix, rest))) => (Some(prefix), rest, bytes),
            None => (None, raw.as_str(), 0),
        };
    let mut out = Vec::new();
    if let Some(prefix) = handoff {
        out.push(UserPart::Boundary(handoff_disclosure(event.seq, prefix)));
    }
    let handoff_ready = handoff.is_some() || !could_carry_inline(&raw);
    if handoff_ready
        && let Some((spans, suffix)) =
            provenance.and_then(|mark| mark.validated_spans(&raw, effective_prefix))
    {
        let marked = MarkedInput {
            seq: event.seq,
            raw: &raw,
            suffix,
            images,
        };
        push_marked_parts(place, marked, spans, &mut out);
        return out;
    }
    push_unmarked_parts(place.session_id, event.seq, input, images, &mut out);
    out
}

fn push_unmarked_parts(
    session_id: &str,
    seq: u64,
    input: &str,
    images: Vec<ImageAttachment>,
    out: &mut Vec<UserPart>,
) {
    let parts = parse_input(input);
    if let [part] = parts.as_slice()
        && !is_engine_part(part)
    {
        out.push(UserPart::Boundary(user_bubble(
            &seq.to_string(),
            part.body,
            images,
            None,
        )));
        return;
    }
    let had_parts = !parts.is_empty();
    for (idx, part) in parts.iter().enumerate() {
        if is_engine_part(part) {
            let id = format!("session-notice-{session_id}-{seq}-{idx}");
            out.push(UserPart::Work(WorkEvent {
                seq,
                part: Some(idx),
                title: notice::title(part.body),
                node: notice::engine_notice(id, None, part.body),
            }));
        } else {
            out.push(UserPart::Boundary(user_bubble(
                &format!("{seq}-{idx}"),
                part.body,
                Vec::new(),
                None,
            )));
        }
    }
    if !images.is_empty() {
        let key = if !had_parts {
            seq.to_string()
        } else {
            format!("{seq}-images")
        };
        out.push(UserPart::Boundary(user_bubble(&key, "", images, None)));
    }
}

struct MarkedInput<'a> {
    seq: u64,
    raw: &'a str,
    suffix: &'a str,
    images: Vec<ImageAttachment>,
}

fn push_marked_parts(
    place: &PostPlace<'_>,
    input: MarkedInput<'_>,
    spans: &[InputSpan],
    out: &mut Vec<UserPart>,
) {
    if let [span] = spans {
        push_single_marked_part(place, input, span, out);
        return;
    }
    let MarkedInput {
        seq,
        raw,
        suffix,
        images,
    } = input;
    for (idx, span) in spans.iter().enumerate() {
        let body = &raw[span.body_start..span.body_end];
        if body.trim().is_empty() {
            continue;
        }
        if span.origin == InputOrigin::Engine {
            let id = format!("session-notice-{}-{seq}-{idx}", place.session_id);
            out.push(UserPart::Work(WorkEvent {
                seq,
                part: Some(idx),
                title: notice::title(body),
                node: notice::session_engine_notice(id, body),
            }));
        } else {
            out.push(UserPart::Boundary(incoming::render_span(
                place,
                &format!("{seq}-{idx}"),
                span,
                body,
                Vec::new(),
            )));
        }
    }
    if !images.is_empty() || !suffix.is_empty() {
        out.push(UserPart::Boundary(user_bubble(
            &format!("{seq}-images"),
            suffix,
            images,
            None,
        )));
    }
}

fn push_single_marked_part(
    place: &PostPlace<'_>,
    input: MarkedInput<'_>,
    span: &InputSpan,
    out: &mut Vec<UserPart>,
) {
    let MarkedInput {
        seq,
        raw,
        suffix,
        images,
    } = input;
    let body = incoming::append_suffix(&raw[span.body_start..span.body_end], suffix);
    if span.origin == InputOrigin::Engine {
        if !body.trim().is_empty() {
            let id = format!("session-notice-{}-{seq}-0", place.session_id);
            out.push(UserPart::Work(WorkEvent {
                seq,
                part: Some(0),
                title: notice::title(&body),
                node: notice::session_engine_notice(id, &body),
            }));
        }
        if !images.is_empty() {
            let key = if body.trim().is_empty() {
                seq.to_string()
            } else {
                format!("{seq}-images")
            };
            out.push(UserPart::Boundary(user_bubble(&key, "", images, None)));
        }
        return;
    }
    if !body.trim().is_empty() || !images.is_empty() {
        out.push(UserPart::Boundary(incoming::render_span(
            place,
            &seq.to_string(),
            span,
            &body,
            images,
        )));
    }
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
