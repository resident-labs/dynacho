use std::collections::{HashMap, HashSet};

use dyna_room::types::{
    Conversation, Delivery, DeliveryState, EventId, FinalReply, PostCreated, Principal,
    ReplyChannel, ReplyKind, SessionId, Surface,
};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError};
use crate::models::{EntryDelivery, FeedEntry};
use crate::store;

pub(crate) struct FinalReplyBatch<'a> {
    pub room_id: &'a str,
    pub from_session: &'a str,
    pub replies: &'a [FinalReply],
    pub ended_posts: &'a [EventId],
    pub text: &'a str,
    pub waiting_notice: Option<&'a str>,
    pub reply_seed: &'a str,
    pub after_seq: u64,
}

pub(crate) async fn deliver_turn_replies<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
) -> Result<Vec<SessionId>, HostError> {
    if let Some(notice) = batch.waiting_notice {
        return deliver_waiting_notice(host, batch, notice).await;
    }
    if !batch.ended_posts.is_empty() {
        return Ok(Vec::new());
    }
    deliver_final_replies(host, batch).await
}

fn end_post_delivery(
    entry: &FeedEntry,
    from_session: &str,
    target_id: &str,
    home: Conversation,
) -> Delivery {
    Delivery {
        seq: entry.seq,
        to: Principal::session(target_id),
        surface: Surface::Session,
        reply: ReplyChannel {
            kind: ReplyKind::Post,
            target: Some(Principal::session(from_session)),
            home,
            reply_to: String::new(),
        },
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
        steered: false,
    }
}

pub(crate) async fn deliver_end_posts<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    batch: &FinalReplyBatch<'_>,
) -> Result<Vec<SessionId>, HostError> {
    if batch.ended_posts.is_empty() {
        return Ok(Vec::new());
    }
    let feed = store::read_feed(host, batch.room_id, batch.after_seq, None).await?;
    let by_id: HashMap<&str, &FeedEntry> = feed.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut targets = Vec::new();
    for reply in batch.replies {
        let Some(target_id) = reply.reply.target.as_ref().and_then(Principal::session_id) else {
            continue;
        };
        let Some(entry) = (target_id != batch.from_session)
            .then(|| by_id.get(reply.posted.as_str()).copied())
            .flatten()
        else {
            continue;
        };
        if entry
            .deliveries
            .iter()
            .any(|d| d.to.session_id() == Some(target_id))
        {
            continue;
        }
        let mut target_rt = load_session(state, host, batch.room_id, target_id).await?;
        if !target_rt
            .value
            .open_deliveries
            .iter()
            .any(|d| d.seq == entry.seq)
        {
            let home = reply.reply.home.clone();
            target_rt
                .value
                .open_deliveries
                .push(end_post_delivery(entry, batch.from_session, target_id, home));
            target_rt.save(host).await?;
        }
        if !targets.iter().any(|s| s == target_id) {
            targets.push(target_id.to_owned());
        }
    }
    Ok(targets)
}

async fn deliver_waiting_notice<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
    notice: &str,
) -> Result<Vec<SessionId>, HostError> {
    let mut targets = Vec::new();
    let mut deliveries = Vec::new();
    for reply in batch.replies {
        if !reply.posted.is_empty() {
            continue;
        }
        let Some(target_id) = reply.reply.target.as_ref().and_then(Principal::session_id) else {
            continue;
        };
        if targets.iter().any(|s| s == target_id) {
            continue;
        }
        targets.push(target_id.to_owned());
        deliveries.push(EntryDelivery::wake(
            target_id,
            Surface::Session,
            ReplyChannel {
                kind: ReplyKind::Post,
                target: Some(Principal::session(batch.from_session)),
                home: reply.reply.home.clone(),
                reply_to: String::new(),
            },
        ));
    }
    let id = format!("{}_wait", batch.reply_seed);
    let written: HashSet<String> = store::read_feed(host, batch.room_id, batch.after_seq, None)
        .await?
        .into_iter()
        .map(|e| e.id)
        .collect();
    if !written.contains(&id) {
        let entry = FeedEntry {
            id,
            seq: 0,
            from: Principal::Engine,
            surface: Surface::Engine,
            post: PostCreated {
                text: notice.to_owned(),
                home: Conversation::Feed,
                mentions: Vec::new(),
                context: String::new(),
                spoken: false,
                source: None,
                hook: String::new(),
            },
            created_at_ms: host.now_ms(),
            deliveries,
            end_turn: false,
        };
        store::append_post(host, batch.room_id, &entry).await?;
    }
    Ok(targets)
}

async fn deliver_final_replies<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
) -> Result<Vec<SessionId>, HostError> {
    let mut targets = Vec::new();
    if batch.text.is_empty() {
        return Ok(targets);
    }
    let written: HashSet<String> = store::read_feed(host, batch.room_id, batch.after_seq, None)
        .await?
        .into_iter()
        .map(|e| e.id)
        .collect();
    for (idx, reply) in batch.replies.iter().enumerate() {
        let Some(target) = reply.reply.target.as_ref() else {
            continue;
        };
        let target_id = target.session_id();
        let id = format!("{}_{idx}", batch.reply_seed);
        let entry = FeedEntry {
            id,
            seq: 0,
            from: Principal::session(batch.from_session),
            surface: Surface::Session,
            post: PostCreated {
                text: batch.text.to_owned(),
                home: reply.reply.home.clone(),
                mentions: vec![target.clone()],
                context: String::new(),
                spoken: false,
                source: None,
                hook: String::new(),
            },
            created_at_ms: host.now_ms(),
            deliveries: target_id
                .map(|id| EntryDelivery::wake(id, Surface::Session, ReplyChannel::none()))
                .into_iter()
                .collect(),
            end_turn: false,
        };
        if !written.contains(&entry.id) {
            store::append_post(host, batch.room_id, &entry).await?;
        }
        let Some(target_id) = target_id else {
            continue;
        };
        if !targets.iter().any(|s| s == target_id) {
            targets.push(target_id.to_owned());
        }
    }
    Ok(targets)
}
