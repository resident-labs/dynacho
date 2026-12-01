use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::deliver::{final_replies, posts_for_replies};
use crate::types::{
    Conversation, Delivery, DeliveryState, EventId, FinalReply, PostEvent, Principal, ReplyChannel,
    SessionId, SessionWaiting, TurnCause, TurnId, TurnOutcome, WaitKind,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeKind {
    EngineRestarted,
    HostDiskLow { host: String },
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
    pub unread_seqs: HashSet<u64>,
    pub turn_posts: Vec<PostEvent>,
    pub ended_posts: Vec<EventId>,
    pub current_wait: Option<SessionWaiting>,
    pub child_at_work: Option<PendingChildWork>,
    pub previous_owed: Vec<ReplyChannel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleOutput {
    pub replies: Vec<FinalReply>,
    pub waiting_notice: Option<String>,
    pub next_owed: Vec<ReplyChannel>,
}

pub fn settle_turn(deliveries: &mut [Delivery], input: &SettleInput) -> SettleOutput {
    requeue_unacknowledged(deliveries, input);
    requeue_unconsumed_and_mark_read(deliveries, input);
    let turn_inputs = collect_turn_inputs(deliveries, input);
    if should_requeue_failed(input) {
        requeue_failed_inputs(deliveries, input);
    }

    let reply_posts = if input.no_reply_posts {
        HashMap::new()
    } else {
        posts_for_replies(&turn_inputs, &input.turn_posts, &input.session)
    };
    let mut replies = final_replies(&turn_inputs, &reply_posts, &input.ended_posts);
    update_discord_reply_to(&mut replies, &turn_inputs);
    retire_reply_of_sent(deliveries, input);

    if input.deferred_retry || input.cause == TurnCause::Closed {
        return SettleOutput {
            replies: Vec::new(),
            waiting_notice: None,
            next_owed: input.previous_owed.clone(),
        };
    }

    let waiting = input.outcome == TurnOutcome::Completed
        && (input.shell_jobs > 0 || input.child_at_work.is_some());
    let waiting_notice = build_waiting_notice(waiting, input);
    let next_owed = settle_replies_owed(waiting, &mut replies, input);

    SettleOutput {
        replies,
        waiting_notice,
        next_owed,
    }
}

fn is_sent_this_turn(d: &Delivery, input: &SettleInput) -> bool {
    d.to.session_id() == Some(input.session.as_str())
        && d.turn.as_deref() == Some(input.turn_id.as_str())
        && matches!(d.state, DeliveryState::Sent { .. })
}

fn requeue_unacknowledged(deliveries: &mut [Delivery], input: &SettleInput) {
    let failed = should_requeue_failed(input);
    if !failed && input.outcome != TurnOutcome::Stopped {
        return;
    }
    for d in deliveries.iter_mut().filter(|d| is_sent_this_turn(d, input)) {
        d.state = DeliveryState::Pending;
        d.turn = None;
        d.wake = false;
        d.steered = false;
    }
}

fn retire_reply_of_sent(deliveries: &mut [Delivery], input: &SettleInput) {
    for d in deliveries.iter_mut().filter(|d| is_sent_this_turn(d, input)) {
        d.reply = ReplyChannel::none();
    }
}

fn requeue_unconsumed_and_mark_read(deliveries: &mut [Delivery], input: &SettleInput) {
    let keep_unread = input.outcome != TurnOutcome::Failed && input.cause != TurnCause::NotStarted;
    for d in deliveries {
        let is_this_turn = d.to.session_id() == Some(input.session.as_str())
            && d.turn.as_deref() == Some(input.turn_id.as_str())
            && d.state == DeliveryState::Taken;
        if !is_this_turn {
            continue;
        }
        if keep_unread && input.unread_seqs.contains(&d.seq) {
            d.state = DeliveryState::Pending;
            d.turn = None;
        } else {
            d.state = DeliveryState::Read;
        }
    }
}

fn collect_turn_inputs(deliveries: &[Delivery], input: &SettleInput) -> Vec<Delivery> {
    deliveries
        .iter()
        .filter(|d| {
            d.to.session_id() == Some(input.session.as_str())
                && d.turn.as_deref() == Some(input.turn_id.as_str())
                && matches!(d.state, DeliveryState::Read | DeliveryState::Sent { .. })
        })
        .cloned()
        .collect()
}

fn should_requeue_failed(input: &SettleInput) -> bool {
    (input.outcome == TurnOutcome::Failed
        && !matches!(
            input.cause,
            TurnCause::OutputLimit | TurnCause::HandlerFailed
        ))
        || input.cause == TurnCause::NotStarted
}

fn requeue_failed_inputs(deliveries: &mut [Delivery], input: &SettleInput) {
    for d in deliveries {
        if d.to.session_id() == Some(input.session.as_str())
            && d.turn.as_deref() == Some(input.turn_id.as_str())
            && matches!(d.state, DeliveryState::Taken | DeliveryState::Read)
        {
            d.state = DeliveryState::Pending;
            d.turn = None;
            d.wake = false;
            d.steered = false;
        }
    }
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

fn build_waiting_notice(waiting: bool, input: &SettleInput) -> Option<String> {
    if !waiting || !input.ended_posts.is_empty() {
        return None;
    }
    let wait = input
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
        })?;
    Some(format!(
        "{}'s turn ended; it is waiting for {}.",
        input.session_name,
        wait.label()
    ))
}

fn settle_replies_owed(
    waiting: bool,
    replies: &mut Vec<FinalReply>,
    input: &SettleInput,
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
                let posted = input.ended_posts.last().cloned().unwrap_or_default();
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
        if d.to.session_id() != Some(session)
            || !d.state.is_open()
        {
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
        if d.to.session_id() != Some(session) || d.state != DeliveryState::Pending || d.turn.is_some()
        {
            continue;
        }
        let superseded = match kinds.get(&d.seq) {
            Some(NoticeKind::EngineRestarted) => newest_restart.is_some_and(|max| d.seq < max),
            Some(NoticeKind::HostDiskLow { host }) => {
                newest_disk.get(host.as_str()).is_some_and(|&max| d.seq < max)
            }
            _ => false,
        };
        if superseded {
            d.state = DeliveryState::Read;
            marked += 1;
        }
    }
    marked
}
