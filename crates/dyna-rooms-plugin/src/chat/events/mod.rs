mod tools;

use std::collections::BTreeMap;

use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, SurfaceBg, TextSize, UiNode, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::manifest::SERVICE;
use crate::chat::nodes::{self, Action};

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

pub(crate) fn build(events: &[SessionEvent], files: &BTreeMap<String, usize>) -> Vec<UiNode> {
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
        flush_tool_run(&mut pending_tools, &results, &mut turn_items);
        match event.kind.as_str() {
            "user_message" => {
                flush_assistant_turn(&mut turn_items, &mut nodes);
                nodes.push(user_message(event));
            }
            "assistant_message" => {
                let show_actions = !next_in_same_turn(&events[idx + 1..]);
                turn_items.push(assistant_message(event, show_actions));
            }
            "cancelled" => turn_items.push(cancelled_note()),
            "error" => turn_items.push(error_note(event)),
            _ => {}
        }
    }
    flush_tool_run(&mut pending_tools, &results, &mut turn_items);
    flush_assistant_turn(&mut turn_items, &mut nodes);
    if !files.is_empty() {
        nodes.push(changed_files(files));
    }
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

fn flush_assistant_turn(turn_items: &mut Vec<UiNode>, out: &mut Vec<UiNode>) {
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
    out: &mut Vec<UiNode>,
) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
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
        if let Some(path) = arg_str(event, "path")
            .or_else(|| result.and_then(|item| item.file_path.as_deref()))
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
            let w_label = if w == 1 { "1 write" } else { &format!("{w} writes") };
            let r_label = if r == 1 { "1 read" } else { &format!("{r} reads") };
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

fn format_user_display_text(text: &str) -> String {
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

fn user_message(event: &SessionEvent) -> UiNode {
    let group_id = format!("msg-{}", event.seq);
    let raw_text = content(&event.payload);
    let display_text = format_user_display_text(&raw_text);
    let images = user_images(&event.payload);
    let mut bubble_children = Vec::new();
    if !images.is_empty() {
        bubble_children.push(UiNode::ImageGallery {
            id: format!("user-imgs-{}", event.seq),
            images,
            thumb_size: Some(72),
        });
    }
    if !display_text.trim().is_empty() {
        bubble_children.push(UiNode::SelectableText {
            id: format!("user-{}", event.seq),
            value: display_text.clone(),
            size: TextSize::Sm,
            tone: UiTone::Default,
        });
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
    let row = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            justify: Some(Justify::End),
            ..NodeStyle::default()
        },
        vec![bubble],
    );
    let actions = user_hover_actions(event, &display_text, &group_id);
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            hover_group: Some(group_id),
            animation: Some(nodes::slide_up()),
            ..NodeStyle::default()
        },
        vec![row, actions],
    )
}

fn assistant_message(event: &SessionEvent, show_actions: bool) -> UiNode {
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

fn user_hover_actions(event: &SessionEvent, text: &str, group_id: &str) -> UiNode {
    let copy = Action::new(&format!("msg-copy-{}", event.seq), "client.clipboard", "copy")
        .icon("copy")
        .tooltip("Copy message")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": text }))
        .build();
    let reference = format!("nacho://session/{}#seq-{}", event.session_id, event.seq);
    let link = Action::new(&format!("msg-link-{}", event.seq), "client.clipboard", "copy")
        .icon("link")
        .tooltip("Copy message link")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": reference }))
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
        vec![copy, link],
    )
}

fn assistant_hover_actions(seq: u64, text: &str, group_id: &str) -> UiNode {
    let copy = Action::new(&format!("msg-copy-{seq}"), "client.clipboard", "copy")
        .icon("copy")
        .tooltip("Copy response")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "text": text }))
        .build();
    let fork = Action::new(&format!("msg-fork-{seq}"), SERVICE, "fork_session")
        .icon("git-fork")
        .tooltip("Fork from this response")
        .variant(ButtonVariant::CompactIcon)
        .payload(json!({ "up_to_seq": seq }))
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
        vec![copy, fork],
    )
}

fn cancelled_note() -> UiNode {
    nodes::text("Stopped.", TextSize::Xs, UiTone::Muted)
}


fn error_note(event: &SessionEvent) -> UiNode {
    let message = content(&event.payload);
    let mut children = vec![nodes::text(&message, TextSize::Sm, UiTone::Danger)];
    if is_model_config_error(&message) {
        children.push(
            Action::new("error-model-settings", "service.ui.shell", "set_view")
                .icon("sliders-horizontal")
                .label("Open Model Settings")
                .variant(ButtonVariant::Secondary)
                .payload(json!({ "view": "settings" }))
                .build(),
        );
    }
    UiNode::Card {
        title: Some("Request failed".to_owned()),
        tone: UiTone::Danger,
        children,
    }
}

fn is_model_config_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("api key")
        || lower.contains("unauthorized")
        || lower.contains("provider")
        || lower.contains("model")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("429")
}

fn changed_files(files: &BTreeMap<String, usize>) -> UiNode {
    let rows = files
        .iter()
        .map(|(path, len)| file_row(path, *len))
        .collect();
    UiNode::Collapsible {
        id: "chat-changed-files".to_owned(),
        title: "Workspace files".to_owned(),
        subtitle: None,
        trailing: Some(files.len().to_string()),
        icon: Some("file-diff".to_owned()),
        tone: UiTone::Muted,
        default_open: false,
        live: false,
        children: rows,
    }
}

fn file_row(path: &str, len: usize) -> UiNode {
    let view = Action::new(&format!("view-{path}"), SERVICE, "open_file")
        .icon("file-code")
        .label("View diff")
        .variant(ButtonVariant::Ghost)
        .payload(json!({ "path": path }))
        .build();
    nodes::justify_row(
        8,
        Justify::Between,
        vec![
            nodes::icon("file-code", 14, UiTone::Muted),
            nodes::text(path, TextSize::Sm, UiTone::Default),
            nodes::text(format!("{len}B"), TextSize::Xs, UiTone::Muted),
            view,
        ],
    )
}
