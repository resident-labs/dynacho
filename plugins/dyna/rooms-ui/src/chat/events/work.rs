use std::collections::BTreeMap;

use dyna_session_contracts::BoxedSubcallRecord;
use nacho_contracts::session::SessionEvent;
use nacho_contracts::ui::{UiNode, UiTone};

use crate::chat::event_run;

use super::tools::is_ok;
use super::{ToolResult, event_call_id, push_tool_rows};

pub(super) struct WorkEvent {
    pub(super) seq: u64,
    pub(super) part: Option<usize>,
    pub(super) title: String,
    pub(super) node: UiNode,
}

pub(super) enum WorkEntry<'a> {
    Tool(&'a SessionEvent),
    Event(Box<WorkEvent>),
}

pub(super) struct WorkContext<'a> {
    pub(super) results: &'a BTreeMap<String, ToolResult>,
    pub(super) subcalls: &'a BTreeMap<String, Vec<BoxedSubcallRecord>>,
}

pub(super) fn flush_run(
    pending: &mut Vec<WorkEntry<'_>>,
    ctx: &WorkContext<'_>,
    session_id: &str,
    keep_open: bool,
    out: &mut Vec<UiNode>,
) {
    if pending.is_empty() {
        return;
    }
    let entries = std::mem::take(pending);
    let summary = summarize(&entries, ctx, session_id);
    let rows = render_rows(entries, ctx);
    if keep_open {
        out.push(event_run::wrap(rows));
        return;
    }
    if summary.tool_calls == 0 {
        if let Some(node) = event_run::render(summary.group_id, &summary.latest_event_title, rows) {
            out.push(node);
        }
        return;
    }
    if summary.work_items < 2 {
        out.push(event_run::wrap(rows));
        return;
    }
    let trailing = (summary.failed_tools > 0).then(|| format!("{} failed", summary.failed_tools));
    out.push(event_run::wrap(vec![UiNode::Collapsible {
        id: summary.group_id,
        title: tool_run_title(summary.tool_calls, summary.subcalls, summary.elapsed_ms),
        subtitle: None,
        trailing,
        icon: None,
        tone: UiTone::Muted,
        default_open: false,
        live: false,
        children: rows,
    }]));
}

struct RunSummary {
    group_id: String,
    work_items: usize,
    tool_calls: usize,
    subcalls: usize,
    failed_tools: usize,
    elapsed_ms: Option<u64>,
    latest_event_title: String,
}

fn summarize(entries: &[WorkEntry<'_>], ctx: &WorkContext<'_>, session_id: &str) -> RunSummary {
    let (first_seq, first_part) = match &entries[0] {
        WorkEntry::Tool(event) => (event.seq, None),
        WorkEntry::Event(event) => (event.seq, event.part),
    };
    let mut work_items = 0usize;
    let mut tool_calls = 0usize;
    let mut subcalls = 0usize;
    let mut failed_tools = 0usize;
    let mut latest_event_title = String::new();
    for entry in entries {
        match entry {
            WorkEntry::Tool(event) => {
                let call_id = event_call_id(event);
                tool_calls += 1;
                let attached = ctx.subcalls.get(call_id).map_or(0, Vec::len);
                subcalls += attached;
                work_items += 1 + attached;
                if ctx.results.get(call_id).is_some_and(|r| !is_ok(r)) {
                    failed_tools += 1;
                }
            }
            WorkEntry::Event(event) => {
                work_items += 1;
                latest_event_title = event.title.clone();
            }
        }
    }
    let elapsed_ms = (tool_calls > 0)
        .then(|| tool_run_elapsed_ms(entries, ctx))
        .flatten();
    RunSummary {
        group_id: group_id(session_id, first_seq, first_part),
        work_items,
        tool_calls,
        subcalls,
        failed_tools,
        elapsed_ms,
        latest_event_title,
    }
}

fn group_id(session_id: &str, first_seq: u64, first_part: Option<usize>) -> String {
    match first_part {
        Some(idx) if idx > 0 => format!("session-events-{session_id}-{first_seq}-{idx}"),
        _ => format!("session-events-{session_id}-{first_seq}"),
    }
}

fn tool_run_elapsed_ms(entries: &[WorkEntry<'_>], ctx: &WorkContext<'_>) -> Option<u64> {
    let mut min_start: Option<u64> = None;
    let mut max_finish: Option<u64> = None;
    for entry in entries {
        let WorkEntry::Tool(event) = entry else {
            continue;
        };
        let call_id = event_call_id(event);
        let (start, finish) = tool_entry_span(ctx.results.get(call_id), ctx.subcalls.get(call_id))?;
        min_start = Some(min_start.map_or(start, |cur| cur.min(start)));
        max_finish = Some(max_finish.map_or(finish, |cur| cur.max(finish)));
    }
    max_finish?.checked_sub(min_start?)
}

fn tool_entry_span(
    result: Option<&ToolResult>,
    subcalls: Option<&Vec<BoxedSubcallRecord>>,
) -> Option<(u64, u64)> {
    let mut min_start: Option<u64> = None;
    let mut max_finish: Option<u64> = None;
    if let Some(item) = result {
        match (item.mcp_started_at_ms, item.mcp_finished_at_ms) {
            (Some(start), Some(finish)) if finish >= start => {
                min_start = Some(start);
                max_finish = Some(finish);
            }
            (None, None) => {}
            _ => return None,
        }
    }
    if let Some(records) = subcalls {
        for sub in records {
            let Ok(start) = u64::try_from(sub.started_at_ms) else {
                continue;
            };
            let Ok(finish) = u64::try_from(sub.finished_at_ms) else {
                continue;
            };
            if finish < start {
                continue;
            }
            min_start = Some(min_start.map_or(start, |cur| cur.min(start)));
            max_finish = Some(max_finish.map_or(finish, |cur| cur.max(finish)));
        }
    }
    Some((min_start?, max_finish?))
}

fn tool_run_title(tool_calls: usize, subcalls: usize, elapsed_ms: Option<u64>) -> String {
    let mut parts = vec![if tool_calls == 1 {
        "1 tool call".to_owned()
    } else {
        format!("{tool_calls} tool calls")
    }];
    if subcalls > 0 {
        parts.push(if subcalls == 1 {
            "1 subcall".to_owned()
        } else {
            format!("{subcalls} subcalls")
        });
    }
    if let Some(ms) = elapsed_ms {
        parts.push(format_elapsed(ms));
    }
    parts.join(" · ")
}

pub(super) fn format_elapsed(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        if tenths < 600 {
            return format!("{}.{}s", tenths / 10, tenths % 10);
        }
    }
    let total_secs = (ms + 500) / 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if secs == 0 {
        format!("{mins}m")
    } else {
        format!("{mins}m {secs}s")
    }
}

fn render_rows(entries: Vec<WorkEntry<'_>>, ctx: &WorkContext<'_>) -> Vec<UiNode> {
    let mut rows = Vec::with_capacity(entries.len());
    let mut pending_tools: Vec<&SessionEvent> = Vec::new();
    for entry in entries {
        match entry {
            WorkEntry::Tool(event) => pending_tools.push(event),
            WorkEntry::Event(event) => {
                push_tool_rows(std::mem::take(&mut pending_tools), ctx, &mut rows);
                rows.push(event.node);
            }
        }
    }
    push_tool_rows(pending_tools, ctx, &mut rows);
    rows
}
