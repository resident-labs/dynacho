use crate::api::{FeedEntry, RoomTree};
use crate::types::{
    Conversation, Delivery, GoalId, PostCreated, Principal, ReplyChannel, ReplyKind,
    Responsibility, ResponsibilityKind, Surface, TurnOutcome,
};

mod parse_input;
pub use parse_input::{InputPart, InputSender, ParsedInputFrame, parse_input};

const INPUT_PREFIX: &str = "[Dyna] From ";
const INPUT_SEPARATOR: &str = "\n\n";
const ENGINE_SENDER: &str = "the Dyna engine";
const REROUTE_PREFIX: &str = "For ";
const REROUTE_REASON: &str = ", which can't receive (";
const REROUTE_END: &str = ").";
const FINAL_REPLY_PREFIX: &str = "Your final response goes to ";
const POSTED_REPLY_PREFIX: &str = "You have already posted to this destination. You may leave the final response blank; any nonblank final response goes to ";
const MULTIPLE_REPLIES: &str = "A nonblank final response can go to multiple destinations. Keep private details out of it.";
const MULTIPLE_REPLIES_WITH_FEED: &str = "A nonblank final response can go to multiple destinations, including the room feed. Keep private details out of it.";
const REPLY_FEED: &str = "in the feed";
const REPLY_DM: &str = "in your DM";
const REPLY_DISCORD: &str = "in Discord";
const NO_AUTO_REPLY: &str = "This input has no automatic reply. Use `post` if someone is waiting for a result from it.";

pub fn responsibility_name(item: &Responsibility) -> String {
    let label = match &item.kind {
        ResponsibilityKind::Turn => "turn",
        ResponsibilityKind::ShellJob => "shell job",
        ResponsibilityKind::Terminal => "terminal",
        ResponsibilityKind::Goal => "goal",
        ResponsibilityKind::Pr => "PR",
        ResponsibilityKind::Issue => "issue",
        ResponsibilityKind::Question => "question",
        ResponsibilityKind::Child => "child",
        ResponsibilityKind::Custom(name) if !name.is_empty() => name.as_str(),
        ResponsibilityKind::Custom(_) => "hold",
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
        "{facts} Continue the work you were doing until the goal is done or you are blocked."
    )
}

pub fn box_update_notice(held: &[Responsibility]) -> String {
    let mut names = Vec::new();
    let mut has_turn = false;
    for item in held {
        match &item.kind {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFrame {
    pub sender: String,
    pub surface: String,
    pub reroute: Option<String>,
    pub reply: String,
}

pub fn frame_field(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

pub fn surface_label(surface: Surface) -> &'static str {
    match surface {
        Surface::Feed | Surface::Service => "in the room feed",
        Surface::Dm => "in your DM",
        Surface::Session => "as a session brief or result",
        Surface::Card => "through a card",
        Surface::Engine => "as a system notice",
    }
}

pub fn frame_principal(tree: &RoomTree, viewer: &str, principal: &Principal) -> String {
    match principal {
        Principal::Owner => "the owner".to_owned(),
        Principal::Engine => ENGINE_SENDER.to_owned(),
        Principal::Service { name } => {
            if name.is_empty() {
                ENGINE_SENDER.to_owned()
            } else {
                format!("service {}", frame_field(name))
            }
        }
        Principal::Session { session } => {
            let sender = tree.sessions.get(session);
            let viewer_parent = tree
                .sessions
                .get(viewer)
                .and_then(|s| s.parent.as_deref());
            let name = sender.map_or(session.as_str(), |s| s.name.as_str());
            let quoted = format!("\"{}\"", frame_field(name));
            if viewer_parent == Some(session.as_str()) {
                format!("your parent {quoted}")
            } else if sender.and_then(|s| s.parent.as_deref()) == Some(viewer) {
                format!("your child {quoted}")
            } else {
                quoted
            }
        }
    }
}

pub fn frame_multiple_replies(includes_feed: bool) -> &'static str {
    if includes_feed {
        MULTIPLE_REPLIES_WITH_FEED
    } else {
        MULTIPLE_REPLIES
    }
}

pub fn frame_final_reply(
    tree: &RoomTree,
    viewer: &str,
    reply: &ReplyChannel,
    already_posted: bool,
) -> String {
    let prefix = if already_posted {
        POSTED_REPLY_PREFIX
    } else {
        FINAL_REPLY_PREFIX
    };
    let target_label = reply
        .target
        .as_ref()
        .map(|p| frame_principal(tree, viewer, p))
        .unwrap_or_else(|| "the owner".to_owned());
    let place = match &reply.home {
        Conversation::Feed => REPLY_FEED,
        Conversation::Dm { .. } => REPLY_DM,
        Conversation::Discord { .. } => REPLY_DISCORD,
    };
    format!("{prefix}{target_label} {place}.")
}

pub fn frame_reply(tree: &RoomTree, viewer: &str, reply: &ReplyChannel) -> String {
    match reply.kind {
        ReplyKind::Final => frame_final_reply(tree, viewer, reply, false),
        ReplyKind::None | ReplyKind::Post => NO_AUTO_REPLY.to_owned(),
    }
}

pub fn input_frame_for_delivery(
    tree: &RoomTree,
    viewer: &str,
    entry: &FeedEntry,
    delivery: &Delivery,
) -> InputFrame {
    let sender = if !entry.post.hook.is_empty() {
        format!("the script of subscription {}", frame_field(&entry.post.hook))
    } else if let Some(src) = &entry.post.source {
        let room_label = if src.room_name.is_empty() {
            &src.room
        } else {
            &src.room_name
        };
        format!(
            "your sibling {}:{}",
            frame_field(room_label),
            frame_field(&src.session_name)
        )
    } else {
        frame_principal(tree, viewer, &entry.from)
    };
    let reroute = delivery
        .meant_for
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| {
            let name = tree.sessions.get(id).map_or(id, |s| s.name.as_str());
            format!(
                "{REROUTE_PREFIX}{}{REROUTE_REASON}{}{REROUTE_END}",
                frame_field(name),
                frame_field(&delivery.why)
            )
        });
    let reply = frame_reply(tree, viewer, &delivery.reply);
    InputFrame {
        sender,
        surface: surface_label(delivery.surface).to_owned(),
        reroute,
        reply,
    }
}

pub fn render_input(frame: &InputFrame, post: &PostCreated) -> String {
    render_input_with_body_span(frame, post).0
}

pub fn render_input_with_body_span(frame: &InputFrame, post: &PostCreated) -> (String, usize, usize) {
    let mut header = format!(
        "{INPUT_PREFIX}{}, {}.",
        frame_field(&frame.sender),
        frame_field(&frame.surface),
    );
    if let Some(reroute) = frame.reroute.as_deref().filter(|s| !s.is_empty()) {
        header.push(' ');
        header.push_str(&frame_field(reroute));
    }
    if !frame.reply.is_empty() {
        header.push(' ');
        header.push_str(&frame_field(&frame.reply));
    }
    let body = render_post(post);
    if body.is_empty() {
        let end = header.len();
        (header, end, end)
    } else {
        let body_start = header.len() + INPUT_SEPARATOR.len();
        let body_end = body_start + body.len();
        (format!("{header}{INPUT_SEPARATOR}{body}"), body_start, body_end)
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
