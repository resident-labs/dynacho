use dyna_room::render::{input_frame_for_delivery, render_input};
use dyna_room::settle::NoticeKind;
use dyna_room::types::{AttachmentRef, DeliveryState, SessionId, SessionState};
use nacho_contracts::agent::{SteerReq, SteerRes};
use serde_json::json;

use crate::api::RoomsState;
use crate::fold::{load_session, standing};
use crate::host::{Host, HostError, call_json};
use crate::manifest::RUNTIMES_SERVICE;
use crate::models::{FeedEntry, RoomTree, SessionRecord, SessionRuntime, SteerItem, box_runtime};
use crate::ops::SteerSessionRes;
use crate::{handoff_admission, handoff_state, store};

pub(crate) struct ActivePost<'a> {
    pub room_id: &'a str,
    pub tree: &'a RoomTree,
    pub seq: u64,
    pub entry: &'a FeedEntry,
}

impl<'a> ActivePost<'a> {
    pub(crate) fn new(
        room_id: &'a str,
        tree: &'a RoomTree,
        seq: u64,
        entry: &'a FeedEntry,
    ) -> Self {
        Self {
            room_id,
            tree,
            seq,
            entry,
        }
    }
}

pub(crate) async fn steer_or_wake<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    post: &ActivePost<'_>,
    mut to_wake: Vec<SessionId>,
) -> Result<(), HostError> {
    if !matches!(post.entry.notice_kind, Some(NoticeKind::JobCompletion(_))) {
        let steered = steer_active_deliveries(state, host, post).await?;
        to_wake.retain(|id| !steered.contains(id));
    }
    for target in to_wake {
        host.spawn_wake(post.room_id.to_owned(), target);
    }
    Ok(())
}

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned)
}

async fn configured_default_runtime<H: Host + ?Sized>(host: &H) -> Option<String> {
    let listed = call_json::<_, _, nacho_contracts::runtime::ListRuntimesRes>(
        host,
        RUNTIMES_SERVICE,
        "list",
        &serde_json::Value::Null,
    )
    .await
    .ok()?;
    let default_id = listed.default_runtime_id.trim();
    if default_id.is_empty() || default_id == "local" {
        return None;
    }
    Some(default_id.to_owned())
}

async fn resolve_sandbox_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) -> Option<String> {
    if let Some(rt) = normalize_runtime(sess.runtime.as_deref()) {
        return (rt != "local").then_some(rt);
    }
    if sess.host.trim() == "local" {
        return None;
    }
    if let Some(rt) = normalize_runtime(room_runtime) {
        return (rt != "local").then_some(rt);
    }
    if let Some(default_rt) = configured_default_runtime(host).await {
        return Some(default_rt);
    }
    box_runtime(remote_runtime, &sess.host).map(str::to_owned)
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    rebind_session_runtime(host, sess, room_runtime, remote_runtime).await;
}

pub(crate) async fn rebind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    let sandbox_rt = resolve_sandbox_runtime(host, sess, room_runtime, remote_runtime).await;
    set_thread_runtime(host, &sess.id, "local").await;
    let sandbox = sandbox_rt.as_deref().unwrap_or("local");
    set_thread_sandbox(host, &sess.id, sandbox).await;
}

pub(crate) async fn rebind_session_in_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) {
    let Ok(Some(meta)) = store::get_meta(host, room_id).await else {
        return;
    };
    let Ok(Some(tree)) = store::get_tree(host, room_id).await else {
        return;
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return;
    };
    rebind_session_runtime(
        host,
        sess,
        meta.runtime.as_deref(),
        state.config.remote_runtime.as_deref(),
    )
    .await;
}

pub(crate) async fn set_thread_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    runtime_id: &str,
) {
    let _ = host
        .call(
            RUNTIMES_SERVICE,
            "set_thread_sandbox",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await;
}

pub(crate) async fn set_thread_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    runtime_id: &str,
) {
    let _ = host
        .call(
            RUNTIMES_SERVICE,
            "set_thread_runtime",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await;
}

async fn admitted_cli<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    rt: &SessionRuntime,
) -> Option<(String, String)> {
    let active = rt.active_turn.as_ref()?;
    if rt.paused || active.parked || active.settlement.is_some() {
        return None;
    }
    let admitted = handoff_state::read(host, session_id).await.ok()??;
    if admitted.room_turn_id != active.turn_id {
        return None;
    }
    let runtime = admitted.binding.runtime.as_deref()?;
    let providers = handoff_admission::providers(host).await.ok()?;
    providers
        .into_iter()
        .find(|provider| {
            provider.id == admitted.binding.provider
                && provider.runtime_id.as_deref() == Some(runtime)
        })
        .map(|provider| (active.turn_id.clone(), provider.service))
}

async fn send_cli_steer<H: Host + ?Sized>(
    host: &H,
    service: &str,
    session_id: &str,
    content: String,
    attachments: Vec<AttachmentRef>,
) -> bool {
    let req = SteerReq {
        session_id: session_id.to_owned(),
        content,
        images: Vec::new(),
        attachments,
        visible: true,
    };
    call_json::<_, _, SteerRes>(host, service, "steer", &req)
        .await
        .is_ok_and(|res| res.queued > 0)
}

pub(crate) async fn steer_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    sess: &SessionRecord,
    text: &str,
) -> Result<SteerSessionRes, HostError> {
    let mut rt = load_session(state, host, room_id, &sess.id).await?;
    let delivered = if let Some((_, service)) = admitted_cli(host, &sess.id, &rt.value).await {
        send_cli_steer(host, &service, &sess.id, text.to_owned(), Vec::new()).await
    } else {
        false
    };
    if !delivered {
        rt.value.queued_steers.push(SteerItem {
            prompt: text.to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
        });
        rt.save(host).await?;
    }
    Ok(SteerSessionRes {
        session_id: sess.id.clone(),
        queued: true,
    })
}

pub(crate) async fn steer_active_deliveries<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    post: &ActivePost<'_>,
) -> Result<Vec<SessionId>, HostError> {
    let mut steered = Vec::new();
    for delivery in &post.entry.deliveries {
        if !delivery.wake {
            continue;
        }
        let Some(target_id) = delivery.to.session_id() else {
            continue;
        };
        let Some(sess) = post.tree.sessions.get(target_id) else {
            continue;
        };
        if sess.state == SessionState::Closed || sess.has_handler() {
            continue;
        }
        if steer_one_delivery(state, host, post, sess).await? {
            steered.push(target_id.to_owned());
        }
    }
    Ok(steered)
}

async fn steer_one_delivery<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    post: &ActivePost<'_>,
    sess: &SessionRecord,
) -> Result<bool, HostError> {
    let status = standing(host, &sess.id).await?;
    if !status.busy || status.paused {
        return Ok(false);
    }
    let mut rt = load_session(state, host, post.room_id, &sess.id).await?;
    let Some((turn_id, service)) = admitted_cli(host, &sess.id, &rt.value).await else {
        return Ok(false);
    };
    let Some(pending) = rt
        .value
        .open_deliveries
        .iter_mut()
        .find(|d| d.seq == post.seq && d.state == DeliveryState::Pending)
    else {
        return Ok(false);
    };
    let frame = input_frame_for_delivery(post.tree, &sess.id, post.entry, pending);
    let content = render_input(&frame, &post.entry.post);
    let attachments = crate::attachments::entry_attachments(post.entry).to_vec();
    if !send_cli_steer(host, &service, &sess.id, content, attachments).await {
        return Ok(false);
    }
    pending.state = DeliveryState::Taken;
    pending.turn = Some(turn_id);
    pending.steered = true;
    rt.save(host).await?;
    Ok(true)
}
