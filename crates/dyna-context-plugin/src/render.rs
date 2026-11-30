use crate::models::{ContextConfig, HoldItem, PoolAccountView, ProfileEntry, RoomSessionRecord};
use crate::time;

const CHILDREN_BUDGET: usize = 1000;
const CHILDREN_MAX_ROWS: usize = 8;
const HOLDS_BUDGET: usize = 1000;
const HOLDS_LINE_BUDGET: usize = 500;
const PROFILES_BUDGET: usize = 1200;
const USAGE_BUDGET: usize = 320;

pub(crate) fn wrap_tag(key: &str, body: &str) -> String {
    format!("<external_{key}>{body}</external_{key}>")
}

pub(crate) fn render_children(children: &[RoomSessionRecord], truncate: bool) -> Option<String> {
    let mut rows: Vec<&RoomSessionRecord> = children
        .iter()
        .filter(|child| !child.state.eq_ignore_ascii_case("closed"))
        .collect();
    if rows.is_empty() {
        return None;
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let formatted: Vec<String> = rows.iter().map(|row| format_child_row(row)).collect();
    if !truncate {
        return Some(formatted.join("\n"));
    }
    Some(truncate_rows(&formatted, CHILDREN_MAX_ROWS, CHILDREN_BUDGET))
}

fn format_child_row(row: &RoomSessionRecord) -> String {
    let state = if row.state.is_empty() {
        "unknown"
    } else {
        row.state.as_str()
    };
    if row.profile.is_empty() {
        format!("{}: {state}", row.name)
    } else {
        format!("{}: {}, {state}", row.name, row.profile)
    }
}

fn truncate_rows(rows: &[String], max_rows: usize, budget: usize) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for row in rows.iter().take(max_rows) {
        let extra = if kept.is_empty() { row.len() } else { row.len() + 1 };
        if !kept.is_empty() && used + extra > budget {
            break;
        }
        kept.push(row.as_str());
        used += extra;
    }
    let omitted = rows.len().saturating_sub(kept.len());
    let mut out = kept.join("\n");
    if omitted > 0 {
        let suffix = format!("\n{omitted} more: context_show");
        let max_prefix = budget.saturating_sub(suffix.len());
        out = truncate_chars(&out, max_prefix);
        out.push_str(&suffix);
    } else {
        out = truncate_chars(&out, budget);
    }
    out
}

pub(crate) fn render_holds(holds: &[HoldItem], truncate: bool) -> Option<String> {
    let items: Vec<String> = holds
        .iter()
        .filter(|hold| hold.kind != "turn")
        .map(|hold| format!("{} {}", hold.kind, hold.id))
        .collect();
    if items.is_empty() {
        return None;
    }
    let line = format!("You still hold: {}.", items.join(", "));
    if !truncate {
        return Some(line);
    }
    let capped = cap_with_ellipsis(&line, HOLDS_LINE_BUDGET);
    Some(cap_with_ellipsis(&capped, HOLDS_BUDGET))
}

pub(crate) fn render_profiles(
    profiles: &[ProfileEntry],
    depth: usize,
    max_depth: usize,
    truncate: bool,
) -> Option<String> {
    if max_depth > 0 && depth >= max_depth {
        return Some(format!(
            "Session depth limit reached ({depth}/{max_depth}); do not spawn more children."
        ));
    }
    if profiles.is_empty() {
        return None;
    }
    let lines: Vec<String> = profiles.iter().map(format_profile_line).collect();
    let joined = lines.join("\n");
    if truncate {
        Some(cap_with_ellipsis(&joined, PROFILES_BUDGET))
    } else {
        Some(joined)
    }
}

fn format_profile_line(entry: &ProfileEntry) -> String {
    let mut line = format!(
        "{}: taste {}, diagnostics {}, intelligence {}, cost {}",
        entry.name, entry.taste, entry.diagnostics, entry.intelligence, entry.cost
    );
    if let Some(max_c) = entry.max_concurrent {
        line.push_str(&format!("; max concurrent {max_c}"));
    }
    if let Some(note) = entry.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        line.push_str(&format!("; {note}"));
    }
    line
}

pub(crate) fn render_usage(accounts: &[PoolAccountView], truncate: bool) -> Option<String> {
    if accounts.is_empty() {
        return None;
    }
    let mut active = Vec::new();
    let mut idle = Vec::new();
    for account in accounts {
        let is_idle = account.idle.unwrap_or(false)
            || (!account.state.is_empty() && !account.state.eq_ignore_ascii_case("active"));
        let line = format_usage_line(account, is_idle);
        if is_idle {
            idle.push(line);
        } else {
            active.push(line);
        }
    }
    active.extend(idle);
    let joined = active.join("\n");
    if truncate {
        Some(cap_with_ellipsis(&joined, USAGE_BUDGET))
    } else {
        Some(joined)
    }
}

fn format_usage_line(account: &PoolAccountView, is_idle: bool) -> String {
    let name = if account.label.is_empty() {
        account.id.as_str()
    } else {
        account.label.as_str()
    };
    let mut line = if let Some(used) = account.used_percent {
        let step = ((used.clamp(0.0, 100.0) as u32) / 10) * 10;
        let window = account.window_label.as_deref().unwrap_or("weekly");
        match account.elapsed_percent {
            Some(elapsed) => format!("{name}: {window} {step}% {}", pace_word(used, elapsed)),
            None => format!("{name}: {window} {step}%"),
        }
    } else {
        let state = if account.state.is_empty() {
            "active"
        } else {
            account.state.as_str()
        };
        format!("{name}: {state}")
    };
    if is_idle {
        line.push_str(" (idle)");
    }
    line
}

fn pace_word(used: f64, elapsed: f64) -> &'static str {
    if used > elapsed + 5.0 {
        "ahead"
    } else if used + 5.0 < elapsed {
        "under"
    } else {
        "on"
    }
}

pub(crate) fn render_time(now_secs: i64, config: &ContextConfig) -> String {
    time::format_time_line(now_secs, config)
}

fn cap_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out = truncate_chars(text, keep);
    out.push_str("...");
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}
