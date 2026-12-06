use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, PostCreated, Principal, ReplyChannel, SessionState, Surface};
use dyna_session_contracts::{
    DeliverReq, DeliverRes, JobCompletion, JobCompletionStatus, JobWait, JobWaitTransition,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde_json::Value;

use crate::api::RoomsState;
use crate::fold::standing;
use crate::host::{Host, HostError, call_json};
use crate::models::{EntryDelivery, FeedEntry};
use crate::{ops, redraw, resp, store};

const COMPLETION_MIGRATION_KEY: &str = "migration:completion_receipts_v1";
const COMPLETION_SCAN_PAGE: usize = 256;

pub(crate) fn completion_key(session_id: &str, job_id: &str) -> String {
    format!("completion/{session_id}/{job_id}")
}

fn legacy_dedupe_key(session_id: &str, job_id: &str) -> String {
    format!("inbox_dedupe:{session_id}:{job_id}")
}

async fn has_kv_flag<H: Host + ?Sized>(host: &H, key: &str) -> Result<bool, HostError> {
    let existing = store::get_kv::<H, Value>(host, store::NS_INDEX, key).await?;
    Ok(matches!(existing, Some(val) if !val.is_null()))
}

pub(crate) async fn on_wait<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    event: &JobWait,
) -> Result<bool, HostError> {
    let Some(room_id) = store::get_session_room(host, &event.session_id).await? else {
        return Ok(false);
    };
    let _session = state
        .gate(&store::sess_key(&event.session_id))
        .hold_owned()
        .await;
    let tree = ops::load_tree(host, &room_id).await?;
    if !tree
        .sessions
        .get(&event.session_id)
        .is_some_and(|s| s.state != SessionState::Closed && !s.has_handler())
    {
        return Ok(false);
    }
    match event.transition {
        JobWaitTransition::Background => {
            resp::hold(
                host,
                &event.session_id,
                resp::KIND_JOB,
                &event.id,
                &event.label,
            )
            .await?;
            Ok(false)
        }
        JobWaitTransition::Cancelled => Ok(resp::list_holds(host, &event.session_id)
            .await?
            .iter()
            .any(|hold| hold.kind == resp::KIND_JOB && hold.id == event.id)),
    }
}

pub(crate) async fn post_completion<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &DeliverReq,
    job: &JobCompletion,
) -> Result<DeliverRes, HostError> {
    let session_id = &req.session_id;
    let skipped = DeliverRes {
        delivered: false,
        woke: false,
    };
    let key = completion_key(session_id, &job.id);
    let legacy = legacy_dedupe_key(session_id, &job.id);
    let Some(room_id) = store::get_session_room(host, session_id).await? else {
        return Ok(skipped);
    };
    let session = state.gate(&store::sess_key(session_id)).hold_owned().await;
    if has_kv_flag(host, &key).await? || has_kv_flag(host, &legacy).await? {
        return Ok(skipped);
    }
    let tree = ops::load_tree(host, &room_id).await?;
    let Some(target) = tree
        .sessions
        .get(session_id)
        .filter(|s| s.state != SessionState::Closed)
    else {
        return Ok(skipped);
    };
    let has_handler = target.has_handler();
    if has_handler && job.status == JobCompletionStatus::Cancelled {
        return Ok(skipped);
    }
    let paused =
        ops::load_meta(host, &room_id).await?.paused || standing(host, session_id).await?.paused;
    store::put_kv(host, store::NS_INDEX, &key, &true).await?;
    let entry = completion_entry(host, req, job, &key);
    let seq = store::append_post(host, &room_id, &entry).await?;
    drop(session);
    let woke = !has_handler && !paused;
    if let Some(handler) = ops::HandlerDelivery::for_session(target, seq) {
        ops::deliver_handler_post(
            state,
            host,
            (&room_id, &entry),
            std::slice::from_ref(&target.name),
            handler,
        )
        .await;
    } else if woke {
        host.spawn_wake(room_id, session_id.clone());
    }
    redraw::emit_ui_updated(host, "post_created").await;
    Ok(DeliverRes {
        delivered: true,
        woke,
    })
}

pub(crate) async fn migrate_completion_receipts<H: Host + ?Sized>(
    host: &H,
) -> Result<(), HostError> {
    if has_kv_flag(host, COMPLETION_MIGRATION_KEY).await? {
        return Ok(());
    }
    migrate_legacy_dedupe_keys(host).await?;
    for room_id in store::get_room_ids(host).await? {
        migrate_room_feed_completions(host, &room_id).await?;
    }
    store::put_kv(host, store::NS_INDEX, COMPLETION_MIGRATION_KEY, &true).await
}

async fn migrate_legacy_dedupe_keys<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let req = KvListReq {
        namespace: store::NS_INDEX.to_owned(),
        prefix: "inbox_dedupe:".to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    for entry in res.entries {
        if entry.value.is_null() {
            continue;
        }
        let Some(rest) = entry.key.strip_prefix("inbox_dedupe:") else {
            continue;
        };
        if rest.starts_with("scope:") {
            continue;
        }
        let Some((session_id, job_id)) = rest.split_once(':') else {
            continue;
        };
        if !session_id.is_empty() && !job_id.is_empty() {
            let key = completion_key(session_id, job_id);
            store::put_kv(host, store::NS_INDEX, &key, &true).await?;
        }
    }
    Ok(())
}

async fn migrate_room_feed_completions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<(), HostError> {
    let mut after_seq = 0;
    loop {
        let page = store::read_feed(host, room_id, after_seq, Some(COMPLETION_SCAN_PAGE)).await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        if last.seq <= after_seq {
            return Err(HostError::new(
                "feed_cursor",
                "Room feed cursor did not advance",
            ));
        }
        for entry in &page {
            let Some(NoticeKind::JobCompletion(job)) = &entry.notice_kind else {
                continue;
            };
            for delivery in &entry.deliveries {
                if let Some(session_id) = delivery.to.session_id() {
                    let key = completion_key(session_id, &job.id);
                    store::put_kv(host, store::NS_INDEX, &key, &true).await?;
                }
            }
        }
        after_seq = last.seq;
    }
}

fn completion_entry<H: Host + ?Sized>(
    host: &H,
    req: &DeliverReq,
    job: &JobCompletion,
    entry_id: &str,
) -> FeedEntry {
    FeedEntry {
        id: entry_id.to_owned(),
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: req.text.clone(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(&req.session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: req.attachments.clone(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::wake_with_timing(
            &req.session_id,
            Surface::Engine,
            ReplyChannel::none(),
            req.immediate,
        )],
        end_turn: false,
        notice_kind: Some(NoticeKind::JobCompletion(job.clone())),
        attachments: Vec::new(),
    }
}
