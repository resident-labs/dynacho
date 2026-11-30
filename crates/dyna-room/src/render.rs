use crate::checkin::{CHECKIN_ROWS, CheckinChild, SessionFailure};
use crate::types::{
    BoxState, CheckinState, GoalId, PostCreated, Responsibility, ResponsibilityKind, TurnOutcome,
};

pub fn responsibility_name(item: &Responsibility) -> String {
    let label = match item.kind {
        ResponsibilityKind::Turn => "turn",
        ResponsibilityKind::ShellJob => "shell job",
        ResponsibilityKind::Terminal => "terminal",
        ResponsibilityKind::Workflow => "workflow run",
        ResponsibilityKind::Goal => "goal",
        ResponsibilityKind::Pr => "PR",
        ResponsibilityKind::Issue => "issue",
        ResponsibilityKind::Question => "question",
        ResponsibilityKind::Child => "child",
    };
    if item.id.is_empty() {
        label.to_owned()
    } else {
        format!("{label} {}", item.id)
    }
}

pub fn responsibility_names(items: &[Responsibility]) -> String {
    items
        .iter()
        .map(responsibility_name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn goal_names(goals: &[GoalId]) -> String {
    goals.join(", ")
}

pub fn with_continue(facts: &str, open_goal: bool) -> String {
    if !open_goal {
        return facts.to_owned();
    }
    format!(
        "{facts} Continue the work you were doing: check `git status` and your goal, reinstall anything you need, and keep going until the goal is done or you are blocked. Don't end your turn just to report progress."
    )
}

pub fn box_update_notice(held: &[Responsibility]) -> String {
    let mut names = Vec::new();
    let mut has_turn = false;
    for item in held {
        match item.kind {
            ResponsibilityKind::Turn => has_turn = true,
            ResponsibilityKind::ShellJob => {
                if item.id.is_empty() {
                    names.push("a shell job".to_owned());
                } else {
                    names.push(item.id.clone());
                }
            }
            ResponsibilityKind::Terminal => names.push("your open terminal".to_owned()),
            _ => {}
        }
    }
    if names.is_empty() {
        return String::new();
    }
    if has_turn {
        names.push("your open turn".to_owned());
    }
    let (end, list) = if names.len() == 1 {
        ("ends", names[0].clone())
    } else {
        let last = names.pop().unwrap_or_default();
        ("end", format!("{} and {last}", names.join(", ")))
    };
    format!(
        "An update is ready for your box. It applies when {list} {end}. Your files and conversation are kept; finished jobs are not, so a job's output after that is only what its end notice shows."
    )
}

fn sanitize_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' | '<' | '>' => {}
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out.trim().to_owned()
}

fn is_tag_ignorable(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{200b}'..='\u{200d}' | '\u{feff}')
}

fn is_outside_tag_at(slice: &str) -> bool {
    let mut chars = slice.chars().peekable();
    if chars.next() != Some('<') {
        return false;
    }
    while chars.peek().copied().is_some_and(is_tag_ignorable) {
        chars.next();
    }
    if chars.peek() == Some(&'/') {
        chars.next();
    }
    while chars.peek().copied().is_some_and(is_tag_ignorable) {
        chars.next();
    }
    for expected in "outside".chars() {
        let Some(actual) = chars.next() else {
            return false;
        };
        if !actual.eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    true
}

fn neutralize_outside_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, ch) in text.char_indices() {
        if ch == '<' && is_outside_tag_at(&text[idx..]) {
            out.push('‹');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn wrap_outside(source: &str, author: &str, text: &str) -> String {
    let src = sanitize_attr(source);
    let src = if src.is_empty() {
        "outside".to_owned()
    } else {
        src
    };
    let auth = sanitize_attr(author);
    let body = neutralize_outside_tags(text);
    if auth.is_empty() {
        format!("<outside source=\"{src}\">\n{body}\n</outside>")
    } else {
        format!("<outside source=\"{src}\" author=\"{auth}\">\n{body}\n</outside>")
    }
}

pub fn render_post(post: &PostCreated) -> String {
    let text = if let Some(src) = &post.source {
        let room_label = if src.room_name.is_empty() {
            &src.room
        } else {
            &src.room_name
        };
        wrap_outside(&format!("room {room_label}"), &src.session_name, &post.text)
    } else if !post.hook.is_empty() {
        wrap_outside(&format!("subscription {}", post.hook), "", &post.text)
    } else {
        post.text.clone()
    };
    if post.context.is_empty() {
        text
    } else if post.spoken {
        format!("{}\n\n{text}", post.context)
    } else {
        format!("{}\n\nRoot's prompt:\n\n{text}", post.context)
    }
}

pub fn render_session_started(goal: &str, done_when: &str, brief: &str) -> String {
    let mut parts = Vec::new();
    if !goal.is_empty() {
        parts.push(format!("Goal: {goal}"));
    }
    if !done_when.is_empty() {
        parts.push(format!("Done when: {done_when}"));
    }
    if !brief.is_empty() {
        parts.push(brief.to_owned());
    }
    parts.join("\n\n")
}

pub fn render_turn_ended(outcome: TurnOutcome, final_text: &str, error: &str) -> String {
    if outcome == TurnOutcome::Failed {
        format!("turn failed: {error}")
    } else {
        final_text.to_owned()
    }
}

pub fn render_checkin(children: &[CheckinChild]) -> String {
    let mut lines =
        vec!["Check-in: these sessions hold open goals and nothing is moving them.".to_owned()];
    for (idx, child) in children.iter().enumerate() {
        if idx == CHECKIN_ROWS {
            lines.push(format!("{} more: session list", children.len() - idx));
            break;
        }
        lines.push(format_checkin_line(child));
    }
    lines.push(
        "Quoted text is the sessions' own words. Progress on the goal clears the stall; a stall that stays goes up the tree."
            .to_owned(),
    );
    lines.join("\n")
}

fn format_checkin_line(child: &CheckinChild) -> String {
    let mut name = child.name.clone();
    if !child.parent.is_empty() {
        name.push_str(" (under ");
        name.push_str(&child.parent);
        name.push(')');
    }
    let state = match child.state {
        CheckinState::Idle => "idle",
        CheckinState::Blocked => "blocked",
        CheckinState::Stopped => "stopped",
    };
    let mut line = format!("- {name}: {state} for {}", round_minutes(child.idle_ms));
    if !child.reason.is_empty() {
        line.push_str(", ");
        line.push_str(&child.reason);
    }
    if child.silent {
        line.push_str(", last turn ended with no reply");
    }
    if child.asking {
        line.push_str(", has an open question for the owner");
    }
    line.push_str(&format!(". {} {:?}", child.goal, clip(&child.text, 100)));
    if child.open > 0 {
        line.push_str(&format!(", {} open items", child.open));
    }
    line
}

pub fn render_failures(failures: &[SessionFailure]) -> String {
    let mut lines = vec!["Sessions failed:".to_owned()];
    for failure in failures {
        let mut name = failure.name.clone();
        if !failure.parent.is_empty() {
            name.push_str(&format!(" (under {}, which cannot take this)", failure.parent));
        }
        let what = match failure.box_state {
            Some(BoxState::Failed) => "its box failed; session restart discards unpushed work",
            Some(BoxState::Lost) => {
                "its box is lost and its turn is not running; the engine is trying to recover it"
            }
            _ => "its turn failed; its input is kept, and its next input starts a new turn",
        };
        let mut line = format!("- {name}: {what}");
        if !failure.cause.is_empty() {
            line.push_str(&format!(" ({})", failure.cause));
        }
        if !failure.reason.is_empty() {
            line.push_str(&format!(". {:?}", clip(&failure.reason, 200)));
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn round_minutes(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes < 120 {
        format!("{minutes}m")
    } else {
        format!("{}h", minutes / 60)
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count > max_chars && max_chars > 0 {
        let prefix: String = collapsed.chars().take(max_chars - 1).collect();
        format!("{prefix}…")
    } else {
        collapsed
    }
}
