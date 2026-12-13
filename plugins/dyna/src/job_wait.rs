use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, PostCreated, Principal, ReplyChannel, SessionState, Surface};
use dyna_session_contracts::{
    AttachmentRef, DeliverReq, DeliverRes, JobCompletion, JobCompletionStatus, JobWait,
    JobWaitTransition,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvListReq, KvListRes};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::RoomsState;
use crate::fold::standing;
use crate::host::{Host, HostError, call_json, decode};
use crate::models::{EntryDelivery, FeedEntry};
use crate::{ops, redraw, resp, store};

const COMPLETION_PREFIX: &str = "completion/";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingCompletion {
    room_id: String,
    session_id: String,
    job: JobCompletion,
    text: String,
    immediate: bool,
    #[serde(default)]
    attachments: Vec<AttachmentRef>,
}

pub(crate) fn completion_key(session_id: &str, job_id: &str) -> String {
    format!("{COMPLETION_PREFIX}{session_id}/{job_id}")
}

fn session_completion_prefix(session_id: &str) -> String {
    format!("{COMPLETION_PREFIX}{session_id}/")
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
    let Some(room_id) = store::get_session_room(host, session_id).await? else {
        return Ok(skipped);
    };
    let session = state.gate(&store::sess_key(session_id)).hold_owned().await;
    let tree = ops::load_tree(host, &room_id).await?;
    let Some(target) = tree
        .sessions
        .get(session_id)
        .filter(|s| s.state != SessionState::Closed)
    else {
        return Ok(skipped);
    };
    if target.has_handler() && job.status == JobCompletionStatus::Cancelled {
        return Ok(skipped);
    }
    let key = completion_key(session_id, &job.id);
    let pending = PendingCompletion {
        room_id,
        session_id: session_id.clone(),
        job: job.clone(),
        text: req.text.clone(),
        immediate: req.immediate,
        attachments: req.attachments.clone(),
    };
    store::put_kv(host, store::NS_INDEX, &key, &pending).await?;
    drop(session);
    let woke = drain_prefix(state, host, &session_completion_prefix(session_id), Some(&key))
        .await
        .unwrap_or(false);
    Ok(DeliverRes {
        delivered: true,
        woke,
    })
}

pub(crate) async fn drain_all_completions<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<(), HostError> {
    let _ = drain_prefix(state, host, COMPLETION_PREFIX, None).await?;
    Ok(())
}

async fn drain_prefix<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    prefix: &str,
    focus_key: Option<&str>,
) -> Result<bool, HostError> {
    let req = KvListReq {
        namespace: store::NS_INDEX.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut focus_woke = false;
    for entry in res.entries {
        let Ok(pending) = decode::<PendingCompletion>(entry.value) else {
            continue;
        };
        if let Ok(Some(woke)) = deliver_pending(state, host, &entry.key, &pending).await
            && focus_key == Some(entry.key.as_str())
        {
            focus_woke = woke;
        }
    }
    Ok(focus_woke)
}

async fn deliver_pending<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    key: &str,
    pending: &PendingCompletion,
) -> Result<Option<bool>, HostError> {
    let session = state
        .gate(&store::sess_key(&pending.session_id))
        .hold_owned()
        .await;
    if store::get_kv::<H, Value>(host, store::NS_INDEX, key)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let tree = ops::load_tree(host, &pending.room_id).await?;
    let Some(target) = tree
        .sessions
        .get(&pending.session_id)
        .filter(|s| s.state != SessionState::Closed)
    else {
        store::del_kv(host, store::NS_INDEX, key).await?;
        return Ok(None);
    };
    let has_handler = target.has_handler();
    if has_handler && pending.job.status == JobCompletionStatus::Cancelled {
        store::del_kv(host, store::NS_INDEX, key).await?;
        return Ok(None);
    }
    let paused = ops::load_meta(host, &pending.room_id).await?.paused
        || standing(host, &pending.session_id).await?.paused;
    let entry = completion_entry(host, pending)?;
    let seq = store::append_post(host, &pending.room_id, &entry).await?;
    drop(session);
    let woke = !has_handler && !paused;
    if let Some(handler) = ops::HandlerDelivery::for_session(target, seq) {
        let outcome = ops::deliver_handler_post(
            state,
            host,
            (&pending.room_id, &entry),
            std::slice::from_ref(&target.name),
            handler,
        )
        .await;
        if outcome == ops::HandlerDeliveryOutcome::Unavailable {
            return Err(HostError::new(
                "handler_unavailable",
                "handler unavailable for job completion delivery",
            ));
        }
    } else if woke {
        host.spawn_wake(pending.room_id.clone(), pending.session_id.clone());
    }
    redraw::emit_ui_updated(host, "post_created").await;
    store::del_kv(host, store::NS_INDEX, key).await?;
    Ok(Some(woke))
}

fn completion_entry<H: Host + ?Sized>(
    host: &H,
    pending: &PendingCompletion,
) -> Result<FeedEntry, HostError> {
    Ok(FeedEntry {
        id: store::generate_id("evt")?,
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: pending.text.clone(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(&pending.session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: pending.attachments.clone(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::wake_with_timing(
            &pending.session_id,
            Surface::Engine,
            ReplyChannel::none(),
            pending.immediate,
        )],
        end_turn: false,
        notice_kind: Some(NoticeKind::JobCompletion(pending.job.clone())),
        host_exported_paths: false,
        attachments: Vec::new(),
    })
}
