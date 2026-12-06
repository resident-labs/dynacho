use std::collections::{HashMap, HashSet};

use dyna_room::settle::PendingChildWork;
use dyna_room::types::{
    Conversation, DeliveryState, PostCreated, Principal, ReplyChannel, SessionId, SessionState,
    SessionWaiting, Surface,
};
use dyna_room::waiting::{HandlerRunState, WaitFact, session_waits};

use dyna_session_contracts::{PendingBackgroundJobs, TOPIC_PENDING_BACKGROUND_JOBS};

use crate::fold::standing;
use crate::host::{Host, HostError, decode, encode};
use crate::models::{EntryDelivery, FeedEntry, RoomTree, SessionRecord, SessionRuntime};
use crate::resp::{self, RespHold};
use crate::store::{self, NS_SESS, generate_id, get_kv, sess_key};

const OWED_REPLY_NOTICE_TEXT: &str = "What you were waiting for is gone without a result: a job lost with its box, or a child that was closed.";

pub(crate) async fn pending_background_jobs<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<usize, HostError> {
    let req = PendingBackgroundJobs {
        session_id: session_id.to_owned(),
        count: 0,
    };
    let reply = host
        .emit_intercept(TOPIC_PENDING_BACKGROUND_JOBS, encode(&req)?)
        .await?;
    if reply.is_null() {
        return Ok(0);
    }
    let res: PendingBackgroundJobs = decode(reply)?;
    Ok(usize::try_from(res.count).unwrap_or(usize::MAX))
}

pub(crate) fn has_pending_wake(rt: &SessionRuntime) -> bool {
    !rt.queued_steers.is_empty()
        || rt
            .open_deliveries
            .iter()
            .any(|d| d.state == DeliveryState::Pending && d.wake)
}

pub(crate) async fn compute_waits<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
) -> Result<HashMap<SessionId, SessionWaiting>, HostError> {
    let mut facts = Vec::new();
    for sess in room_tree.sessions.values() {
        if sess.state == SessionState::Closed {
            continue;
        }
        let busy = standing(host, &sess.id).await?.busy;
        let holds = resp::list_holds(host, &sess.id).await?;
        let boxed_jobs = if busy {
            0
        } else {
            pending_background_jobs(host, &sess.id).await?
        };
        facts.push(wait_fact(sess, busy, &holds, boxed_jobs));
    }
    Ok(session_waits(&facts))
}

fn wait_fact(
    sess: &SessionRecord,
    busy: bool,
    holds: &[RespHold],
    boxed_jobs: usize,
) -> WaitFact {
    let jobs = holds.iter().filter(|h| resp::is_job_kind(&h.kind)).count() + boxed_jobs;
    let owner_pending = holds
        .iter()
        .filter(|h| resp::is_owner_kind(&h.kind))
        .count();
    let handler = if sess.is_handler_managed() {
        if busy {
            HandlerRunState::Running {
                name: sess.name.clone(),
            }
        } else {
            HandlerRunState::Idle {
                name: sess.name.clone(),
            }
        }
    } else {
        HandlerRunState::None
    };
    WaitFact {
        id: sess.id.clone(),
        parent: sess.parent.clone(),
        name: sess.name.clone(),
        jobs,
        owner_pending,
        turn_running: busy,
        handler,
    }
}

pub(crate) async fn find_child_at_work<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    room_tree: &RoomTree,
    parent_id: &str,
) -> Result<Option<PendingChildWork>, HostError> {
    let mut names = Vec::new();
    for sess in room_tree.sessions.values() {
        if sess.state == SessionState::Closed || sess.parent.as_deref() != Some(parent_id) {
            continue;
        }
        if child_is_at_work(host, room_id, &sess.id).await? {
            names.push(sess.name.clone());
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    names.sort();
    Ok(Some(PendingChildWork {
        count: names.len(),
        min_name: names.into_iter().next().unwrap_or_default(),
    }))
}

async fn descendant_is_at_work<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    room_tree: &RoomTree,
    session_id: &str,
) -> Result<bool, HostError> {
    let mut visited = HashSet::from([session_id]);
    let mut pending = vec![session_id];
    while let Some(parent_id) = pending.pop() {
        for sess in room_tree.sessions.values() {
            if sess.state == SessionState::Closed
                || sess.parent.as_deref() != Some(parent_id)
                || !visited.insert(sess.id.as_str())
            {
                continue;
            }
            if child_is_at_work(host, room_id, &sess.id).await? {
                return Ok(true);
            }
            pending.push(&sess.id);
        }
    }
    Ok(false)
}

async fn child_is_at_work<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    child_id: &str,
) -> Result<bool, HostError> {
    let rt = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(child_id))
        .await?
        .unwrap_or_default();
    if rt.active_turn.is_some() || has_pending_wake(&rt) || !rt.replies_owed.is_empty() {
        return Ok(true);
    }
    let holds = resp::list_holds(host, child_id).await?;
    if holds.iter().any(|h| resp::is_job_kind(&h.kind))
        || pending_background_jobs(host, child_id).await? > 0
    {
        return Ok(true);
    }
    let feed = store::read_feed(host, room_id, rt.watermark, None).await?;
    Ok(feed.iter().any(|e| {
        e.deliveries
            .iter()
            .any(|d| d.to.session_id() == Some(child_id) && d.wake)
    }))
}

pub(crate) async fn wake_stranded_owed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    room_tree: &RoomTree,
    session_id: &str,
) -> Result<bool, HostError> {
    let holds = resp::list_holds(host, session_id).await?;
    if holds.iter().any(|h| resp::is_job_kind(&h.kind))
        || pending_background_jobs(host, session_id).await? > 0
    {
        return Ok(false);
    }
    if descendant_is_at_work(host, room_id, room_tree, session_id).await? {
        return Ok(false);
    }
    let entry = FeedEntry {
        id: generate_id("evt")?,
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: OWED_REPLY_NOTICE_TEXT.to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::batched_wake(
            session_id,
            Surface::Engine,
            ReplyChannel::none(),
        )],
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    store::append_post(host, room_id, &entry).await?;
    Ok(true)
}
