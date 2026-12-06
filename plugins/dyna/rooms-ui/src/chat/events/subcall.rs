use std::collections::{BTreeMap, BTreeSet};

use dyna_session_contracts::{BoxedSubcallOutcome, BoxedSubcallRecord, EVENT_BOXED_SUBCALL};
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{TextSize, UiNode, UiTone};

use crate::chat::nodes;

use super::tools::{tool_icon, tool_name};
use super::{ToolResult, event_call_id, work};

const MONO_SIZE_PX: u16 = 11;
const SUBCALL_INDENT_PX: u16 = 22;

pub(super) fn collect(
    events: &[SessionEvent],
    results: &BTreeMap<String, ToolResult>,
) -> BTreeMap<String, Vec<BoxedSubcallRecord>> {
    let mut run_to_call: BTreeMap<String, String> = BTreeMap::new();
    let mut claimed_calls: BTreeSet<String> = BTreeSet::new();
    for event in events {
        if event.kind != "tool_call" || !is_code_exec(&tool_name(event)) {
            continue;
        }
        let call_id = event_call_id(event);
        if call_id.is_empty() {
            continue;
        }
        let Some(run_id) = results
            .get(call_id)
            .and_then(|res| extract_job_run_id(&res.output))
        else {
            continue;
        };
        run_to_call.insert(run_id.to_owned(), call_id.to_owned());
        claimed_calls.insert(call_id.to_owned());
    }

    let mut by_call: BTreeMap<String, Vec<BoxedSubcallRecord>> = BTreeMap::new();
    let mut unlinked_calls: Vec<String> = Vec::new();
    for event in events {
        match event.kind.as_str() {
            "tool_call" if is_code_exec(&tool_name(event)) => {
                let call_id = event_call_id(event);
                if !call_id.is_empty() && !claimed_calls.contains(call_id) {
                    unlinked_calls.push(call_id.to_owned());
                }
            }
            EVENT_BOXED_SUBCALL => {
                let Some(record) = parse_record(event) else {
                    continue;
                };
                let target = if let Some(call_id) = run_to_call.get(&record.run_id) {
                    Some(call_id.clone())
                } else if let Some(call_id) = unlinked_calls.pop() {
                    claimed_calls.insert(call_id.clone());
                    run_to_call.insert(record.run_id.clone(), call_id.clone());
                    Some(call_id)
                } else {
                    None
                };
                if let Some(call_id) = target {
                    by_call.entry(call_id).or_default().push(record);
                }
            }
            _ => {}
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

fn is_code_exec(name: &str) -> bool {
    let name = name.strip_prefix("Run ").unwrap_or(name);
    matches!(
        name,
        "code_exec" | "mcp__sandbox__code_exec" | "mcp_sandbox_code_exec" | "sandbox/code_exec"
    )
}

fn extract_job_run_id(output: &str) -> Option<&str> {
    let rest = output.strip_prefix("[job ")?;
    let (run_id, _) = rest.split_once("] ")?;
    let run_id = run_id.trim();
    (!run_id.is_empty()).then_some(run_id)
}
