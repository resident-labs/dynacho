use std::collections::BTreeMap;

use dyna_session_contracts::BoxedSubcallRecord;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};
use serde_json::Value;

use crate::chat::nodes;

use super::{ToolResult, subcall};

pub(super) fn tool_call(
    event: &SessionEvent,
    results: &BTreeMap<String, ToolResult>,
    subcalls: Option<&[BoxedSubcallRecord]>,
) -> UiNode {
    let call_id = event
        .payload
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = tool_name(event);
    let result = results.get(call_id);
    let succeeded = result.is_none_or(is_ok);
    let tone = if succeeded {
        UiTone::Default
    } else {
        UiTone::Danger
    };
    let mut children = call_input(event);
    if let Some(records) = subcalls {
        children.extend(records.iter().map(subcall::render_row));
    }
    if let Some(item) = result {
        children.extend(output(item));
        if !item.images.is_empty() {
            children.push(UiNode::ImageGallery {
                id: format!("tool-images-{call_id}"),
                images: item.images.clone(),
                thumb_size: Some(96),
            });
        }
    }
    UiNode::Collapsible {
        id: format!("tool-{call_id}"),
        title: tool_title(event, &name, result),
        subtitle: tool_subtitle(event, &name, result),
        trailing: Some(tool_trailing(&name, result)),
        icon: Some(tool_icon(&name, result).to_owned()),
        tone,
        default_open: false,
        live: false,
        children,
    }
}

pub(super) fn is_ok(result: &ToolResult) -> bool {
    result
        .ok
        .unwrap_or_else(|| result.exit_code.is_none_or(|code| code == 0))
}

fn call_input(event: &SessionEvent) -> Vec<UiNode> {
    let code = event
        .payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !code.trim().is_empty() {
        let language = event
            .payload
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("shell");
        return vec![UiNode::Code {
            value: code.to_owned(),
            language: Some(language.to_owned()),
        }];
    }
    let Some(args) = event.payload.get("arguments") else {
        return Vec::new();
    };
    if args.is_null() {
        return Vec::new();
    }
    let formatted = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
    vec![UiNode::Code {
        value: formatted,
        language: Some("json".to_owned()),
    }]
}

pub(super) fn arg_str<'a>(event: &'a SessionEvent, key: &str) -> Option<&'a str> {
    event
        .payload
        .get("arguments")
        .and_then(|args| args.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn arg_u64(event: &SessionEvent, key: &str) -> Option<u64> {
    event
        .payload
        .get("arguments")
        .and_then(|args| args.get(key))
        .and_then(Value::as_u64)
}

fn compact_snippet(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or(text).trim();
    if first.chars().count() <= max_chars {
        return first.to_owned();
    }
    let prefix: String = first.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

fn tool_title(event: &SessionEvent, name: &str, result: Option<&ToolResult>) -> String {
    match name {
        "read_file" | "write_file" | "edit_file" => arg_str(event, "path")
            .or_else(|| result.and_then(|item| item.file_path.as_deref()))
            .unwrap_or(name)
            .to_owned(),
        "run_command" | "code_exec" => {
            if let Some(desc) = arg_str(event, "description") {
                return desc.to_owned();
            }
            if let Some(cmd) = arg_str(event, "command") {
                return compact_snippet(cmd, 56);
            }
            if let Some(code) = arg_str(event, "code")
                .or_else(|| event.payload.get("code").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return compact_snippet(code, 56);
            }
            if name == "run_command" {
                "Run command".to_owned()
            } else {
                "Run script".to_owned()
            }
        }
        "list_files" => arg_str(event, "path")
            .map_or_else(|| "List files".to_owned(), |path| format!("List {path}")),
        "search_files" => arg_str(event, "query")
            .map_or_else(|| "Search files".to_owned(), |q| format!("Search \"{q}\"")),
        other => other.to_owned(),
    }
}

fn tool_subtitle(event: &SessionEvent, name: &str, result: Option<&ToolResult>) -> Option<String> {
    if name == "read_file" {
        return match (arg_u64(event, "start_line"), arg_u64(event, "end_line")) {
            (Some(start), Some(end)) => Some(format!("L{start}-{end}")),
            (Some(start), None) => Some(format!("L{start}+")),
            _ => None,
        };
    }
    if matches!(name, "write_file" | "edit_file") {
        return None;
    }
    if matches!(name, "run_command" | "code_exec") {
        let tier = result.and_then(|item| backend_tier(&item.backend_used));
        if let Some(item) = result
            && !is_ok(item)
        {
            return match (tier, item.exit_code.filter(|&code| code != 0)) {
                (Some(label), Some(code)) => Some(format!("{label} · exit {code}")),
                (None, Some(code)) => Some(format!("exit {code}")),
                (Some(label), None) => Some(label.to_owned()),
                (None, None) => None,
            };
        }
        return tier.map(str::to_owned);
    }
    let item = result?;
    if !item.summary.is_empty() {
        return Some(item.summary.clone());
    }
    if !item.backend_used.is_empty() {
        return Some(item.backend_used.clone());
    }
    item.file_path.clone()
}

fn backend_tier(backend: &str) -> Option<&'static str> {
    let lower = backend.to_ascii_lowercase();
    if lower.contains("container") {
        Some("container")
    } else if lower.contains("shell") || lower.contains("isolate") {
        Some("isolate")
    } else if lower.contains("wasm") {
        Some("wasm")
    } else {
        None
    }
}

fn tool_trailing(name: &str, result: Option<&ToolResult>) -> String {
    let Some(item) = result else {
        return "running".to_owned();
    };
    if item.additions + item.deletions > 0 {
        return format!("+{} -{}", item.additions, item.deletions);
    }
    if matches!(name, "write_file" | "edit_file") && is_ok(item) {
        return "+0 -0".to_owned();
    }
    if item.ok.is_some() {
        return if is_ok(item) { "ok" } else { "failed" }.to_owned();
    }
    match item.exit_code {
        Some(0) | None => "ok".to_owned(),
        Some(code) => format!("exit {code}"),
    }
}

pub(super) fn tool_icon(name: &str, result: Option<&ToolResult>) -> &'static str {
    match name {
        "read_file" => "eye",
        "write_file" | "edit_file" => "file-pen-line",
        "list_files" => "folder",
        "search_files" => "search",
        "web_fetch" => "globe",
        "delegate_task" | "task_status" | "task_cancel" => "bot",
        "launch_thread" | "list_threads" | "read_thread" | "send_to_thread" | "wait_thread" => {
            "git-fork"
        }
        "swarm_title" | "swarm_add" | "swarm_post" | "swarm_read" | "swarm_status"
        | "swarm_kill" => "users",
        "run_command" | "code_exec" => "terminal",
        _ => match result {
            Some(item) if !item.files_modified.is_empty() || item.file_path.is_some() => {
                "file-pen-line"
            }
            _ => "terminal",
        },
    }
}

pub(super) fn tool_name(event: &SessionEvent) -> String {
    event
        .payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("code_exec")
        .to_owned()
}

fn output(result: &ToolResult) -> Vec<UiNode> {
    let mut children = Vec::new();
    if !result.output.is_empty() {
        children.push(UiNode::Code {
            value: result.output.clone(),
            language: None,
        });
    }
    if !result.stdout.is_empty() {
        children.push(UiNode::Code {
            value: result.stdout.clone(),
            language: None,
        });
    }
    if !result.stderr.is_empty() {
        children.push(UiNode::Code {
            value: result.stderr.clone(),
            language: None,
        });
    }
    if !result.files_modified.is_empty() {
        children.push(nodes::text(
            format!("modified: {}", result.files_modified.join(", ")),
            TextSize::Xs,
            UiTone::Muted,
        ));
    }
    children
}
