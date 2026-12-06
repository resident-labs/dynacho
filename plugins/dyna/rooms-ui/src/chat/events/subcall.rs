use std::collections::{BTreeMap, HashSet};

use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};
use serde_json::Value;

use crate::chat::nodes;

use super::tools::{tool_icon, tool_name};
use super::{ToolResult, work};

const MONO_SIZE_PX: u16 = 11;
const SUBCALL_INDENT_PX: u16 = 22;

fn is_code_exec_tool(name: &str) -> bool {
    let name = name.strip_prefix("Run ").unwrap_or(name);
    matches!(
        name,
        "code_exec" | "mcp__sandbox__code_exec" | "mcp_sandbox_code_exec" | "sandbox/code_exec"
    )
}

pub(super) fn collect(
    events: &[SessionEvent],
    results: &BTreeMap<String, ToolResult>,
) -> BTreeMap<String, Vec<BoxedSubcallRecord>> {
    let code_exec_calls: HashSet<&str> = events
        .iter()
        .filter(|event| event.kind == "tool_call" && is_code_exec_tool(&tool_name(event)))
        .filter_map(|event| event.payload.get("call_id").and_then(Value::as_str))
        .collect();

    let mut run_to_call: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (call_id, res) in results {
        if !code_exec_calls.contains(call_id.as_str()) {
            continue;
        }
        let Some(run_id) = res.boxed_run_id.as_deref() else {
            continue;
        };
        match run_to_call.get_mut(run_id) {
            None => {
                run_to_call.insert(run_id.to_owned(), Some(call_id.clone()));
            }
            Some(slot) if slot.as_deref() != Some(call_id.as_str()) => {
                *slot = None;
            }
            _ => {}
        }
    }

    let mut by_call: BTreeMap<String, Vec<BoxedSubcallRecord>> = BTreeMap::new();
    for event in events {
        if event.kind != EVENT_BOXED_SUBCALL {
            continue;
        }
        let Some(record) = parse_record(event) else {
            continue;
        };
        if let Some(call_id) = run_to_call.get(&record.run_id).and_then(Option::as_deref) {
            by_call.entry(call_id.to_owned()).or_default().push(record);
        }
    }
    by_call
}

pub(super) fn render_row(record: &BoxedSubcallRecord) -> UiNode {
    let tool_tone = match record.outcome {
        BoxedSubcallOutcome::Ok => UiTone::Default,
        BoxedSubcallOutcome::Error | BoxedSubcallOutcome::Denied => UiTone::Danger,
    };
    let tool_text = UiNode::RichText {
        value: record.tool.clone(),
        size: TextSize::Xs,
        tone: tool_tone,
        bold: false,
        mono: true,
        color: None,
        size_px: Some(MONO_SIZE_PX),
        weight: None,
    };
    let icon = tool_icon(&record.tool, None);
    let trailing = trailing_node(record.outcome, record.duration_ms);
    nodes::indented_activity_row(
        SUBCALL_INDENT_PX,
        icon,
        tool_text,
        Some(trailing),
        Some(nodes::slide_up()),
    )
}

fn trailing_node(outcome: BoxedSubcallOutcome, duration_ms: u64) -> UiNode {
    let (label, tone) = match outcome {
        BoxedSubcallOutcome::Ok => (
            format!("ok · {}", work::format_elapsed(duration_ms)),
            UiTone::Muted,
        ),
        BoxedSubcallOutcome::Error => (
            format!("error · {}", work::format_elapsed(duration_ms)),
            UiTone::Danger,
        ),
        BoxedSubcallOutcome::Denied => ("denied".to_owned(), UiTone::Danger),
    };
    nodes::text(label, TextSize::Xs, tone)
}

fn parse_record(event: &SessionEvent) -> Option<BoxedSubcallRecord> {
    let mut record: BoxedSubcallRecord = serde_json::from_value(event.payload.clone()).ok()?;
    let run_id = record.run_id.trim().to_owned();
    let subcall_id = record.subcall_id.trim().to_owned();
    let tool = record.tool.trim().to_owned();
    if run_id.is_empty() || subcall_id.is_empty() || tool.is_empty() {
        return None;
    }
    record.run_id = run_id;
    record.subcall_id = subcall_id;
    record.tool = tool;
    Some(record)
}
