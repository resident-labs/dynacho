use super::{
    ENGINE_SENDER, FINAL_REPLY_PREFIX, INPUT_PREFIX, INPUT_SEPARATOR, NO_AUTO_REPLY, REPLY_DISCORD,
    REPLY_DM, REPLY_FEED, REROUTE_END, REROUTE_PREFIX, REROUTE_REASON, surface_label,
};
use crate::types::Surface;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRelation {
    Parent,
    Child,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSender<'a> {
    Owner,
    Engine,
    Session {
        name: &'a str,
        relation: SessionRelation,
    },
    Sibling(&'a str),
    Service(&'a str),
    Subscription(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedInputFrame<'a> {
    pub sender: InputSender<'a>,
    pub surface: Surface,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputPart<'a> {
    pub body: &'a str,
    pub frame: Option<ParsedInputFrame<'a>>,
}

pub fn parse_input(input: &str) -> Vec<InputPart<'_>> {
    let headers = input.match_indices(INPUT_PREFIX).filter_map(|(offset, _)| {
        if offset != 0 && !input[..offset].ends_with(INPUT_SEPARATOR) {
            return None;
        }
        let fields = input[offset + INPUT_PREFIX.len()..].split('\n').next()?;
        let end = offset + INPUT_PREFIX.len() + fields.len();
        let start = if end == input.len() {
            end
        } else if input[end..].starts_with(INPUT_SEPARATOR) {
            end + INPUT_SEPARATOR.len()
        } else {
            return None;
        };
        let frame = parse_header_fields(fields)?;
        Some((
            offset.saturating_sub(INPUT_SEPARATOR.len()),
            Some((start, frame)),
        ))
    });
    let mut parts = Vec::new();
    let mut start = 0;
    let mut frame = None;
    for (end, next) in headers.chain(std::iter::once((input.len(), None))) {
        if start < end {
            parts.push(InputPart {
                body: &input[start..end],
                frame,
            });
        }
        if let Some((next_start, next_frame)) = next {
            start = next_start;
            frame = Some(next_frame);
        }
    }
    parts
}

fn parse_header_fields(fields: &str) -> Option<ParsedInputFrame<'_>> {
    for (comma, separator) in fields.match_indices(", ") {
        let Some(sender) = parse_sender(&fields[..comma]) else {
            continue;
        };
        let rest = &fields[comma + separator.len()..];
        for surface in [
            Surface::Feed,
            Surface::Dm,
            Surface::Session,
            Surface::Card,
            Surface::Engine,
        ] {
            if let Some(tail) = rest
                .strip_prefix(surface_label(surface))
                .and_then(|s| s.strip_prefix('.'))
                && valid_header_tail(tail)
            {
                return Some(ParsedInputFrame { sender, surface });
            }
        }
    }
    None
}

fn parse_sender(label: &str) -> Option<InputSender<'_>> {
    if label == ENGINE_SENDER {
        return Some(InputSender::Engine);
    }
    if label == "the owner" {
        return Some(InputSender::Owner);
    }
    let (relation, session) = if let Some(rest) = label.strip_prefix("your parent ") {
        (SessionRelation::Parent, rest)
    } else if let Some(rest) = label.strip_prefix("your child ") {
        (SessionRelation::Child, rest)
    } else {
        (SessionRelation::Other, label)
    };
    if let Some(name) = session
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return Some(InputSender::Session { name, relation });
    }
    if let Some(name) = label
        .strip_prefix("service ")
        .filter(|name| !name.is_empty())
    {
        return Some(InputSender::Service(name));
    }
    if let Some(name) = label
        .strip_prefix("the script of subscription ")
        .filter(|name| !name.is_empty())
    {
        return Some(InputSender::Subscription(name));
    }
    if let Some(source) = label
        .strip_prefix("your sibling ")
        .filter(|source| source.contains(':'))
    {
        return Some(InputSender::Sibling(source));
    }
    None
}

fn valid_header_tail(tail: &str) -> bool {
    let Some(reroute) = tail
        .strip_prefix(' ')
        .and_then(|tail| tail.strip_prefix(REROUTE_PREFIX))
    else {
        return valid_reply(tail);
    };
    reroute
        .split_once(REROUTE_REASON)
        .is_some_and(|(_, reason)| {
            reason
                .match_indices(REROUTE_END)
                .any(|(offset, end)| valid_reply(&reason[offset + end.len()..]))
        })
}

fn valid_reply(tail: &str) -> bool {
    let Some(reply) = tail.strip_prefix(' ') else {
        return tail.is_empty();
    };
    matches!(
        reply,
        NO_AUTO_REPLY
            | "No reply is delivered."
            | "No reply is delivered. Your final text is not posted; use `post` to send a result someone is waiting for."
    ) || reply
        .strip_prefix(FINAL_REPLY_PREFIX)
        .and_then(|reply| reply.strip_suffix('.'))
        .is_some_and(|reply| {
            [REPLY_FEED, REPLY_DM, REPLY_DISCORD].iter().any(|&place| {
                reply
                    .strip_suffix(place)
                    .and_then(|target| target.strip_suffix(' '))
                    .and_then(parse_sender)
                    .is_some()
            })
        })
}
