use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::tree::Tree;
use crate::types::{
    Conversation, Delivery, DeliveryState, DeliveryTiming, EventId, FinalReply, PostEvent,
    Principal, ReplyChannel, ReplyKind, SessionId, Surface,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipient {
    pub session: SessionId,
    pub explicit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryInput {
    pub event_id: EventId,
    pub seq: u64,
    pub from: Principal,
    pub surface: Surface,
    pub recipients: Vec<Recipient>,
    pub has_mentions: bool,
    pub home: Conversation,
    pub reply_to: EventId,
    pub immediate_override: bool,
}

pub fn is_immediate(tree: &Tree, from: &Principal, to: &str, immediate_override: bool) -> bool {
    if immediate_override {
        return true;
    }
    match from {
        Principal::Owner => true,
        Principal::Session { session } => {
            tree.above(session, to)
                || (tree.parent(session).is_some() && tree.parent(session) == tree.parent(to))
        }
        Principal::Engine | Principal::Service { .. } => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Destination {
    pub target: Principal,
    pub home: Conversation,
}

impl Tree {
    pub fn deliveries(&self, input: &DeliveryInput) -> Vec<Delivery> {
        let mut fallback = Vec::new();
        let recipients: &[Recipient] = if !input.has_mentions
            && input.recipients.is_empty()
            && input.surface == Surface::Feed
            && input.from == Principal::Owner
        {
            if let Some(root) = self.root() {
                fallback.push(Recipient {
                    session: root.to_owned(),
                    explicit: true,
                });
            }
            &fallback
        } else {
            &input.recipients
        };

        let mut out: Vec<Delivery> = Vec::new();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for recipient in recipients {
            if input.from.session_id() == Some(recipient.session.as_str()) {
                continue;
            }
            if let Some(&idx) = seen.get(recipient.session.as_str()) {
                if recipient.explicit {
                    out[idx].reply = self.reply_channel(input, recipient);
                }
                continue;
            }
            seen.insert(&recipient.session, out.len());
            out.push(Delivery {
                seq: input.seq,
                to: Principal::session(recipient.session.clone()),
                surface: input.surface,
                reply: self.reply_channel(input, recipient),
                wake: true,
                timing: DeliveryTiming::from_immediate(is_immediate(
                    self,
                    &input.from,
                    &recipient.session,
                    input.immediate_override,
                )),
                state: DeliveryState::Pending,
                turn: None,
                meant_for: None,
                why: String::new(),
                steered: false,
                attachment_claimed: Default::default(),
            });
        }
        out
    }

    fn reply_channel(&self, input: &DeliveryInput, recipient: &Recipient) -> ReplyChannel {
        if !recipient.explicit || matches!(input.surface, Surface::Engine | Surface::Service) {
            return ReplyChannel::none();
        }
        let mut reply = ReplyChannel {
            kind: ReplyKind::None,
            target: Some(input.from.clone()),
            home: input.home.clone(),
            reply_to: String::new(),
        };
        if matches!(input.surface, Surface::Dm | Surface::Card) || input.from == Principal::Owner {
            reply.kind = ReplyKind::Final;
            reply.reply_to = if input.surface == Surface::Feed && input.reply_to.is_empty() {
                input.event_id.clone()
            } else {
                input.reply_to.clone()
            };
        } else if input.surface == Surface::Session
            && input
                .from
                .session_id()
                .is_some_and(|from| self.above(&recipient.session, from))
        {
            reply.kind = ReplyKind::Post;
        } else if self.parent(&recipient.session) == input.from.session_id() {
            reply.kind = ReplyKind::Final;
        } else {
            reply.kind = ReplyKind::Post;
        }
        reply
    }
}

pub fn posts_for_replies(
    inputs: &[Delivery],
    events: &[PostEvent],
    session: &str,
) -> HashMap<Destination, EventId> {
    inputs
        .iter()
        .filter_map(|input| {
            let channel = &input.reply;
            let event = last_reply_post(channel, events, session)?;
            let destination = Destination {
                target: channel.target.clone()?,
                home: channel.home.clone(),
            };
            Some((destination, event.id.clone()))
        })
        .collect()
}

pub fn last_reply_post<'a>(
    channel: &ReplyChannel,
    events: &'a [PostEvent],
    session: &str,
) -> Option<&'a PostEvent> {
    if channel.kind != ReplyKind::Final {
        return None;
    }
    let target = channel.target.as_ref()?;
    events.iter().rev().find(|event| {
        event.from.session_id() == Some(session)
            && channel.home == event.post.home
            && ((*target == Principal::Owner && event.post.mentions.is_empty())
                || event.post.mentions.contains(target))
    })
}

pub fn final_replies(
    inputs: &[Delivery],
    posts: &HashMap<Destination, EventId>,
    ended: &[EventId],
) -> Vec<FinalReply> {
    let mut seen: HashSet<Destination> = HashSet::new();
    let mut replies = Vec::new();
    for input in inputs {
        let channel = &input.reply;
        if channel.kind != ReplyKind::Final {
            continue;
        }
        let Some(target) = &channel.target else {
            continue;
        };
        let key = Destination {
            target: target.clone(),
            home: channel.home.clone(),
        };
        if !seen.insert(key.clone()) {
            continue;
        }
        let mut posted = posts.get(&key).cloned().unwrap_or_default();
        if let Some(last_end) = ended.last()
            && !ended.contains(&posted)
        {
            posted = last_end.clone();
        }
        replies.push(FinalReply {
            reply: channel.clone(),
            posted,
        });
    }
    replies
}
