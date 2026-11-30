use std::collections::BTreeMap;

use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{Axis, ButtonVariant, NodeStyle, TextSize, UiNode, UiTone};
use serde_json::{Value, json};

use crate::chat::nodes::{self, Action};

use super::ToolResult;

pub(super) fn tool_call(event: &SessionEvent, results: &BTreeMap<String, ToolResult>) -> UiNode {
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
    if let Some(item) = result {
        children.extend(output(item));
    }
    let collapsible = UiNode::Collapsible {
        id: format!("tool-{call_id}"),
        title: tool_title(event, &name, result),
        subtitle: tool_subtitle(event, &name, result),
        trailing: Some(tool_trailing(&name, result)),
        icon: Some(tool_icon(&name, result).to_owned()),
        tone,
        default_open: false,
        live: false,
        children,
    };
    let links = spawned_thread_links(&name, result, call_id);
    if links.is_empty() {
        return collapsible;
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(3),
            ..NodeStyle::default()
        },
        vec![
            collapsible,
            nodes::boxed(
                NodeStyle {
                    axis: Axis::Horizontal,
                    padding_x: Some(22),
                    gap: Some(6),
                    ..NodeStyle::default()
                },
                links,
            ),
        ],
    )
}

fn spawned_thread_links(name: &str, result: Option<&ToolResult>, call_id: &str) -> Vec<UiNode> {
    if !matches!(name, "swarm_add" | "delegate_task" | "launch_thread") {
        return Vec::new();
    }
    let Some(item) = result else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&item.output) else {
        return Vec::new();
    };
    let mut targets: Vec<(String, String)> = Vec::new();
    if let Some(arr) = parsed.get("spawned").and_then(Value::as_array) {
        for member in arr {
            if let (Some(n), Some(sid)) = (
                member.get("name").and_then(Value::as_str),
                member.get("session_id").and_then(Value::as_str),
            ) {
                targets.push((format!("Watch @{n}"), sid.to_owned()));
            }
        }
    }
    if let Some(sid) = parsed.pointer("/task/child_session_id").and_then(Value::as_str) {
        let label = parsed
            .pointer("/task/title")
            .and_then(Value::as_str)
            .map_or_else(|| "Watch subagent".to_owned(), |t| format!("Watch {t}"));
        targets.push((compact_snippet(&label, 30), sid.to_owned()));
    }
    if let Some(sid) = parsed.pointer("/session/id").and_then(Value::as_str) {
        let label = parsed
            .pointer("/session/title")
            .and_then(Value::as_str)
            .map_or_else(|| "Open thread".to_owned(), |t| format!("Open {t}"));
        targets.push((compact_snippet(&label, 30), sid.to_owned()));
    }
    targets
        .into_iter()
        .map(|(label, sid)| {
            Action::new(
                &format!("watch-{call_id}-{sid}"),
                "service.ui.shell",
                "select_session",
            )
            .icon("arrow-up-right")
            .label(&label)
            .variant(ButtonVariant::Ghost)
            .payload(json!({ "session_id": sid }))
            .build()
        })
        .collect()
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
        other => orchestration_tool_title(event, other),
    }
}

fn orchestration_tool_title(event: &SessionEvent, name: &str) -> String {
    match name {
        "delegate_task" => arg_str(event, "title")
            .or_else(|| arg_str(event, "task"))
            .map_or_else(
                || "Delegate subagent".to_owned(),
                |text| format!("Delegate: {}", compact_snippet(text, 44)),
            ),
        "task_status" => arg_str(event, "task_id")
            .map_or_else(|| "Check subagent".to_owned(), |id| format!("Status {id}")),
        "task_cancel" => arg_str(event, "task_id")
            .map_or_else(|| "Cancel subagent".to_owned(), |id| format!("Cancel {id}")),
        "launch_thread" => arg_str(event, "title")
            .map_or_else(|| "Launch thread".to_owned(), |t| format!("Launch \"{t}\"")),
        "list_threads" => "List threads".to_owned(),
        "read_thread" => arg_str(event, "thread_id")
            .map_or_else(|| "Read thread".to_owned(), |id| format!("Read {id}")),
        "send_to_thread" => arg_str(event, "thread_id")
            .map_or_else(|| "Message thread".to_owned(), |id| format!("Send to {id}")),
        "wait_thread" => arg_str(event, "thread_id")
            .map_or_else(|| "Wait for thread".to_owned(), |id| format!("Wait {id}")),
        "swarm_title" => arg_str(event, "title")
            .map_or_else(|| "Name swarm".to_owned(), |t| format!("Swarm: {t}")),
        "swarm_add" => arg_str(event, "name")
            .map_or_else(|| "Spawn swarm worker".to_owned(), |n| format!("Spawn @{n}")),
        "swarm_post" => arg_str(event, "body").map_or_else(
            || "Post to swarm".to_owned(),
            |body| format!("Board: {}", compact_snippet(body, 48)),
        ),
        "swarm_read" => "Read swarm board".to_owned(),
        "swarm_status" => "Swarm status".to_owned(),
        "swarm_kill" => arg_str(event, "name")
            .map_or_else(|| "Stop worker".to_owned(), |n| format!("Kill @{n}")),
        _ => name.to_owned(),
    }
}

fn tool_subtitle(
    event: &SessionEvent,
    name: &str,
    result: Option<&ToolResult>,
) -> Option<String> {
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

fn tool_icon(name: &str, result: Option<&ToolResult>) -> &'static str {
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

