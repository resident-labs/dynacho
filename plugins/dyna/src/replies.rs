use std::collections::{HashMap, HashSet};

use dyna_room::deliver::is_immediate;
use dyna_room::route::{Endpoint, receiver};
use dyna_room::settle::NoticeKind;
use dyna_room::tree::Tree;
use dyna_room::types::{
    Conversation, Delivery, DeliveryState, DeliveryTiming, EventId, FinalReply, PostCreated,
    Principal, ReplyChannel, ReplyKind, SessionId, Surface,
};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError};
use crate::models::{EntryDelivery, FeedEntry, RoomTree};
use crate::store;

pub(crate) struct FinalReplyBatch<'a> {
    pub room_id: &'a str,
    pub from_session: &'a str,
    pub tree: &'a RoomTree,
    pub replies: &'a [FinalReply],
    pub ended_posts: &'a [EventId],
    pub text: &'a str,
    pub waiting_notice: Option<&'a str>,
    pub blank_notice: Option<&'a str>,
    pub reply_seed: &'a str,
    pub after_seq: u64,
}

struct ReplyRouter {
    tree: Tree,
    endpoints: HashMap<SessionId, Endpoint>,
    from: Principal,
}

impl ReplyRouter {
    fn new(batch: &FinalReplyBatch<'_>) -> Self {
        Self {
            tree: batch.tree.tree(),
            endpoints: batch.tree.endpoints(),
            from: Principal::session(batch.from_session),
        }
    }

    fn route(&self, target_id: &str) -> (SessionId, Option<SessionId>, String) {
        match receiver(&self.tree, &self.endpoints, &self.from, target_id) {
            Ok(routed) if routed.to != target_id => {
                (routed.to, Some(target_id.to_owned()), routed.why)
            }
            _ => (target_id.to_owned(), None, String::new()),
        }
    }

    fn entry(&self, target_id: &str, surface: Surface) -> EntryDelivery {
        let (to, meant_for, why) = self.route(target_id);
        let immediate = is_immediate(&self.tree, &self.from, &to, false);
        EntryDelivery {
            meant_for,
            why,
            ..EntryDelivery::wake_with_timing(&to, surface, ReplyChannel::none(), immediate)
        }
    }

    fn waiting_entry(&self, target_id: &str, reply: ReplyChannel) -> (SessionId, EntryDelivery) {
        let (to, meant_for, why) = self.route(target_id);
        let delivery = EntryDelivery {
            meant_for,
            why,
            ..EntryDelivery::batched_wake(&to, Surface::Session, reply)
        };
        (to, delivery)
    }
}

pub(crate) async fn deliver_turn_replies<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
    dm_notice_seq: &mut Option<u64>,
) -> Result<Vec<SessionId>, HostError> {
    if let Some(notice) = batch.waiting_notice {
        return deliver_waiting_notice(host, batch, notice).await;
    }
    if batch
        .replies
        .iter()
        .any(|r| is_owner_dm(&r.reply, batch.from_session))
    {
        *dm_notice_seq = None;
    }
    if !batch.ended_posts.is_empty() {
        return Ok(Vec::new());
    }
    deliver_final_replies(host, batch, dm_notice_seq).await
}

fn is_owner_dm(reply: &ReplyChannel, session_id: &str) -> bool {
    reply.target == Some(Principal::Owner)
        && matches!(&reply.home, Conversation::Dm { session } if session == session_id)
}

fn end_post_delivery(
    entry: &FeedEntry,
    from_session: &str,
    routed: (SessionId, Option<SessionId>, String),
    home: Conversation,
    immediate: bool,
) -> Delivery {
    let (to, meant_for, why) = routed;
    Delivery {
        seq: entry.seq,
        to: Principal::session(to),
        surface: Surface::Session,
        reply: ReplyChannel {
            kind: ReplyKind::Post,
            target: Some(Principal::session(from_session)),
            home,
            reply_to: String::new(),
        },
        wake: true,
        timing: DeliveryTiming::from_immediate(immediate),
        state: DeliveryState::Pending,
        turn: None,
        meant_for,
        why,
        steered: false,
        attachment_claimed: Default::default(),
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
    let router = ReplyRouter::new(batch);
    let ended: HashSet<_> = batch.ended_posts.iter().collect();
    let mut by_id = HashMap::new();
    store::scan_feed(host, batch.room_id, batch.after_seq, u64::MAX, |entry| {
        if ended.contains(&entry.id) {
            by_id.insert(entry.id.clone(), entry);
        }
    })
    .await?;
    let mut targets = Vec::new();
    for reply in batch.replies {
        let Some(target_id) = reply.reply.target.as_ref().and_then(Principal::session_id) else {
            continue;
        };
        let routed = router.route(target_id);
        let delivered_id = routed.0.as_str();
        let Some(entry) = (target_id != batch.from_session && delivered_id != batch.from_session)
            .then(|| by_id.get(&reply.posted))
            .flatten()
        else {
            continue;
        };
        if entry
            .deliveries
            .iter()
            .any(|d| d.to.session_id() == Some(delivered_id))
        {
            continue;
        }
        let mut target_rt = load_session(state, host, batch.room_id, delivered_id).await?;
        let wake_id = routed.0.clone();
        if !target_rt
            .value
            .open_deliveries
            .iter()
            .any(|d| d.seq == entry.seq)
        {
            let home = reply.reply.home.clone();
            let immediate = is_immediate(&router.tree, &router.from, &wake_id, false);
            target_rt.value.open_deliveries.push(end_post_delivery(
                entry,
                batch.from_session,
                routed,
                home,
                immediate,
            ));
            target_rt.save(host).await?;
        }
        if !targets.iter().any(|s| s == &wake_id) {
            targets.push(wake_id);
        }
    }
    Ok(targets)
}

async fn deliver_waiting_notice<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
    notice: &str,
) -> Result<Vec<SessionId>, HostError> {
    let router = ReplyRouter::new(batch);
    let mut targets = Vec::new();
    let mut deliveries = Vec::new();
    for reply in batch.replies {
        if !reply.posted.is_empty() {
            continue;
        }
        let Some(target_id) = reply.reply.target.as_ref().and_then(Principal::session_id) else {
            continue;
        };
        let (to, delivery) = router.waiting_entry(
            target_id,
            ReplyChannel {
                kind: ReplyKind::Post,
                target: Some(Principal::session(batch.from_session)),
                home: reply.reply.home.clone(),
                reply_to: String::new(),
            },
        );
        if targets.iter().any(|s| s == &to) {
            continue;
        }
        targets.push(to);
        deliveries.push(delivery);
    }
    let id = format!("{}_wait", batch.reply_seed);
    let mut written = false;
    store::scan_feed(host, batch.room_id, batch.after_seq, u64::MAX, |e| {
        written |= e.id == id;
    })
    .await?;
    if !written {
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
                attachments: Vec::new(),
            },
            created_at_ms: host.now_ms(),
            deliveries,
            end_turn: false,
            notice_kind: None,
            host_exported_paths: false,
            attachments: Vec::new(),
        };
        store::append_post(host, batch.room_id, &entry).await?;
    }
    Ok(targets)
}

fn reply_entry(
    batch: &FinalReplyBatch<'_>,
    reply: &FinalReply,
    router: &ReplyRouter,
    idx: usize,
    now_ms: i64,
) -> Option<FeedEntry> {
    let target = reply.reply.target.as_ref()?;
    let notice = batch.blank_notice.filter(|_| {
        matches!(target, Principal::Owner | Principal::Session { .. })
            && !matches!(reply.reply.home, Conversation::Discord { .. })
    });
    let (text, from, surface, notice_kind) = match notice {
        Some(_) if !reply.posted.is_empty() => return None,
        Some(text) => (
            text,
            Principal::Engine,
            Surface::Engine,
            Some(NoticeKind::BlankFinalReply),
        ),
        None if batch.text.is_empty() => return None,
        None => (
            batch.text,
            Principal::session(batch.from_session),
            Surface::Session,
            None,
        ),
    };
    let deliveries = target.session_id().map(|id| router.entry(id, surface));
    Some(FeedEntry {
        id: format!("{}_{idx}", batch.reply_seed),
        seq: 0,
        from,
        surface,
        post: PostCreated {
            text: text.to_owned(),
            home: reply.reply.home.clone(),
            mentions: vec![target.clone()],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: now_ms,
        deliveries: deliveries.into_iter().collect(),
        end_turn: false,
        notice_kind,
        host_exported_paths: false,
        attachments: Vec::new(),
    })
}

async fn deliver_final_replies<H: Host + ?Sized>(
    host: &H,
    batch: &FinalReplyBatch<'_>,
    dm_notice_seq: &mut Option<u64>,
) -> Result<Vec<SessionId>, HostError> {
    let mut targets = Vec::new();
    if batch.replies.is_empty() || (batch.text.is_empty() && batch.blank_notice.is_none()) {
        return Ok(targets);
    }
    let router = ReplyRouter::new(batch);
    let mut written = HashMap::new();
    let prefix = format!("{}_", batch.reply_seed);
    store::scan_feed(host, batch.room_id, batch.after_seq, u64::MAX, |entry| {
        if entry.id.starts_with(&prefix) {
            written.insert(entry.id, entry.seq);
        }
    })
    .await?;
    for (idx, reply) in batch.replies.iter().enumerate() {
        let Some(entry) = reply_entry(batch, reply, &router, idx, host.now_ms()) else {
            continue;
        };
        let seq = match written.get(&entry.id) {
            Some(seq) => *seq,
            None => store::append_post(host, batch.room_id, &entry).await?,
        };
        if entry.notice_kind.is_some() && is_owner_dm(&reply.reply, batch.from_session) {
            *dm_notice_seq = Some(seq);
        }
        for id in entry.deliveries.iter().filter_map(|d| d.to.session_id()) {
            if !targets.iter().any(|s| s == id) {
                targets.push(id.to_owned());
            }
        }
    }
    Ok(targets)
}
