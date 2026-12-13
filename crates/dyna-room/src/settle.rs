use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::deliver::{final_replies, last_reply_post, posts_for_replies};
use crate::types::{
    Conversation, Delivery, DeliveryState, EventId, FinalReply, PostEvent, Principal, ReplyChannel,
    SessionId, SessionWaiting, TurnCause, TurnId, TurnOutcome, WaitKind,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeKind {
    BlankFinalReply,
    EngineRestarted,
    HostDiskLow { host: String },
    JobCompletion(dyna_session_contracts::JobCompletion),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChildWork {
    pub count: usize,
    pub min_name: String,
}

#[derive(Debug, Clone)]
pub struct SettleInput {
    pub session: SessionId,
    pub session_name: String,
    pub turn_id: TurnId,
    pub outcome: TurnOutcome,
    pub cause: TurnCause,
    pub final_text: String,
    pub deferred_retry: bool,
    pub no_reply_posts: bool,
    pub shell_jobs: usize,
    pub turn_posts: Vec<PostEvent>,
    pub ended_posts: Vec<EventId>,
    pub current_wait: Option<SessionWaiting>,
    pub child_at_work: Option<PendingChildWork>,
    pub previous_owed: Vec<ReplyChannel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleOutput {
    pub replies: Vec<FinalReply>,
    pub blank_reply_notice: Option<String>,
    pub waiting_notice: Option<String>,
    pub wait: Option<SessionWaiting>,
    pub next_owed: Vec<ReplyChannel>,
}

pub fn settle_turn(deliveries: &mut [Delivery], input: &SettleInput) -> SettleOutput {
    let turn_inputs = consume_turn_inputs(deliveries, input);

    let reply_posts = if input.no_reply_posts {
        HashMap::new()
    } else {
        posts_for_replies(&turn_inputs, &input.turn_posts, &input.session)
    };
    let mut replies = final_replies(&turn_inputs, &reply_posts, &input.ended_posts);
    update_discord_reply_to(&mut replies, &turn_inputs);

    if input.deferred_retry || input.cause == TurnCause::Closed {
        let mut next_owed = input.previous_owed.clone();
        if input.deferred_retry {
            record_waiting_debt(&mut next_owed, &replies, input);
        }
        return SettleOutput {
            replies: Vec::new(),
            blank_reply_notice: None,
            waiting_notice: None,
            wait: None,
            next_owed,
        };
    }

    let waiting = input.outcome == TurnOutcome::Completed
        && (input.shell_jobs > 0 || input.child_at_work.is_some());
    let wait = waiting.then(|| wait_reason(input)).flatten();
    let waiting_notice = wait
        .as_ref()
        .filter(|_| input.ended_posts.is_empty())
        .map(|wait| {
            format!(
                "{}'s turn ended; it is waiting for {}.",
                input.session_name,
                wait.label()
            )
        });
    let blank_reply_notice = blank_reply_notice(input, waiting);
    let next_owed = settle_replies_owed(waiting, &mut replies, input, blank_reply_notice.is_some());

    SettleOutput {
        replies,
        blank_reply_notice,
        waiting_notice,
        wait,
        next_owed,
    }
}

fn blank_reply_notice(input: &SettleInput, waiting: bool) -> Option<String> {
    (!waiting
        && input.current_wait.is_none()
        && input.outcome == TurnOutcome::Completed
        && input.cause == TurnCause::None
        && !input.no_reply_posts
        && input.ended_posts.is_empty()
        && input.final_text.trim().is_empty())
    .then(|| {
        format!(
            "{}'s turn ended without returning an answer.",
            input.session_name
        )
    })
}

fn consume_turn_inputs(deliveries: &mut [Delivery], input: &SettleInput) -> Vec<Delivery> {
    deliveries
        .iter_mut()
        .filter(|d| {
            d.to.session_id() == Some(input.session.as_str())
                && d.turn.as_deref() == Some(input.turn_id.as_str())
        })
        .filter_map(|d| {
            if d.state == DeliveryState::Taken {
                d.state = DeliveryState::Read;
            }
            (d.state == DeliveryState::Read).then(|| d.clone())
        })
        .collect()
}

fn update_discord_reply_to(replies: &mut [FinalReply], inputs: &[Delivery]) {
    for reply in replies {
        if !matches!(reply.reply.home, Conversation::Discord { .. }) {
            continue;
        }
        for input in inputs {
            if input.reply.home == reply.reply.home {
                reply.reply.reply_to = input.reply.reply_to.clone();
            }
        }
    }
}

fn wait_reason(input: &SettleInput) -> Option<SessionWaiting> {
    input
        .current_wait
        .clone()
        .or_else(|| {
            (input.shell_jobs > 0).then(|| SessionWaiting {
                kind: WaitKind::Jobs,
                count: input.shell_jobs,
                name: String::new(),
            })
        })
        .or_else(|| {
            input.child_at_work.as_ref().map(|c| SessionWaiting {
                kind: WaitKind::Children,
                count: c.count,
                name: c.min_name.clone(),
            })
        })
}

fn settle_replies_owed(
    waiting: bool,
    replies: &mut Vec<FinalReply>,
    input: &SettleInput,
    blank_final: bool,
) -> Vec<ReplyChannel> {
    let mut later = input.previous_owed.clone();
    if waiting {
        record_waiting_debt(&mut later, replies, input);
    }
    if !waiting || !input.ended_posts.is_empty() {
        let mut remaining = Vec::new();
        for to in later {
            if waiting && !matches!(to.target, Some(Principal::Session { .. })) {
                remaining.push(to);
                continue;
            }
            let already = replies
                .iter()
                .any(|r| r.reply.target == to.target && r.reply.home == to.home);
            if !already {
                let posted = if blank_final && !matches!(to.home, Conversation::Discord { .. }) {
                    last_reply_post(&to, &input.turn_posts, &input.session).map(|p| p.id.clone())
                } else {
                    input.ended_posts.last().cloned()
                }
                .unwrap_or_default();
                replies.push(FinalReply { reply: to, posted });
            }
        }
        later = remaining;
    }
    later
}

fn record_waiting_debt(later: &mut Vec<ReplyChannel>, replies: &[FinalReply], input: &SettleInput) {
    for reply in replies {
        if matches!(reply.reply.home, Conversation::Discord { .. }) {
            if !discord_text(reply, input).is_empty() {
                later.retain(|to| to.home != reply.reply.home);
            }
            for item in later.iter_mut() {
                if item.home == reply.reply.home {
                    *item = reply.reply.clone();
                }
            }
        }
        let owes_session = matches!(reply.reply.target, Some(Principal::Session { .. }))
            && input.ended_posts.is_empty();
        let owes_owner = matches!(reply.reply.target, Some(Principal::Owner))
            && !matches!(reply.reply.home, Conversation::Discord { .. })
            && input.ended_posts.is_empty()
            && reply.posted.is_empty();
        let owes_discord = matches!(reply.reply.home, Conversation::Discord { .. })
            && input.final_text.is_empty()
            && reply.posted.is_empty();
        let already = later
            .iter()
            .any(|to| to.target == reply.reply.target && to.home == reply.reply.home);
        if (owes_session || owes_owner || owes_discord) && !already {
            later.push(reply.reply.clone());
        }
    }
}

fn discord_text<'a>(reply: &FinalReply, input: &'a SettleInput) -> &'a str {
    if reply.posted.is_empty() {
        return &input.final_text;
    }
    if input.ended_posts.is_empty() {
        return "";
    }
    input
        .turn_posts
        .iter()
        .find(|p| p.id == reply.posted)
        .map_or(&input.final_text, |p| &p.post.text)
}

pub fn mark_superseded_notices(
    deliveries: &mut [Delivery],
    session: &str,
    kinds: &HashMap<u64, NoticeKind>,
) -> usize {
    let mut newest_restart: Option<u64> = None;
    let mut newest_disk: HashMap<&str, u64> = HashMap::new();
    for d in deliveries.iter() {
        if d.to.session_id() != Some(session) || !d.state.is_open() {
            continue;
        }
        match kinds.get(&d.seq) {
            Some(NoticeKind::EngineRestarted) => {
                newest_restart = Some(newest_restart.map_or(d.seq, |cur| cur.max(d.seq)));
            }
            Some(NoticeKind::HostDiskLow { host }) => {
                let entry = newest_disk.entry(host.as_str()).or_insert(d.seq);
                *entry = (*entry).max(d.seq);
            }
            _ => {}
        }
    }
    let mut marked = 0;
    for d in deliveries.iter_mut() {
        if d.to.session_id() != Some(session)
            || d.state != DeliveryState::Pending
            || d.turn.is_some()
        {
            continue;
        }
        let superseded = match kinds.get(&d.seq) {
            Some(NoticeKind::EngineRestarted) => newest_restart.is_some_and(|max| d.seq < max),
            Some(NoticeKind::HostDiskLow { host }) => newest_disk
                .get(host.as_str())
                .is_some_and(|&max| d.seq < max),
            _ => false,
        };
        if superseded {
            d.state = DeliveryState::Read;
            marked += 1;
        }
    }
    marked
}
