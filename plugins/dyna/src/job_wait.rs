use dyna_room::settle::NoticeKind;
use dyna_room::types::{Conversation, PostCreated, Principal, ReplyChannel, SessionState, Surface};
use dyna_session_contracts::{
    DeliverReq, DeliverRes, JobCompletion, JobCompletionStatus, JobWait, JobWaitTransition,
};

use crate::api::RoomsState;
use crate::fold::standing;
use crate::host::{Host, HostError};
use crate::models::{EntryDelivery, FeedEntry};
use crate::{ops, redraw, resp, store};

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
    // Order the append against close. Neither an address nor the current
    // holder of a responsibility can retarget an execution result.
    let session = state.gate(&store::sess_key(session_id)).hold_owned().await;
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
    let entry = completion_entry(host, req, job)?;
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
        // Scheduling a room turn leaves the input pending until claim.
        host.spawn_wake(room_id, session_id.clone());
    }
    redraw::emit_ui_updated(host, "post_created").await;
    Ok(DeliverRes {
        delivered: true,
        woke,
    })
}

fn completion_entry<H: Host + ?Sized>(
    host: &H,
    req: &DeliverReq,
    job: &JobCompletion,
) -> Result<FeedEntry, HostError> {
    Ok(FeedEntry {
        id: store::generate_id("evt")?,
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
    })
}
