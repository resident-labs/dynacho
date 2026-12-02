use dyna_room::render::{input_frame_for_delivery, render_input};
use dyna_room::types::{
    AttachmentRef, Conversation, DeliveryState, PostCreated, Principal, ReplyChannel, SessionId,
    SessionState, Surface,
};
use nacho_contracts::agent::{SteerReq, SteerRes};
use serde_json::json;

use crate::api::RoomsState;
use crate::fold::{load_session, standing};
use crate::host::{Host, HostError, call_json};
use crate::manifest::{PROFILES_SERVICE, RUNTIMES_SERVICE};
use crate::models::{
    EntryDelivery, FeedEntry, RoomTree, SessionRecord, SteerItem, box_runtime,
};
use crate::ops::SteerSessionRes;
use crate::profile::TurnModel;
use crate::store;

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
    let steered = steer_active_deliveries(state, host, post).await?;
    to_wake.retain(|id| !steered.contains(id));
    for target in to_wake {
        host.spawn_wake(post.room_id.to_owned(), target);
    }
    Ok(())
}

pub(crate) fn requires_local_loop(provider: &str) -> bool {
    provider.trim().starts_with("service.")
}

async fn resolve_profile_route<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> (Option<String>, bool) {
    let name = profile.trim();
    if name.is_empty() {
        return (None, false);
    }
    let Ok(model) =
        call_json::<_, _, TurnModel>(host, PROFILES_SERVICE, "resolve", &json!({ "name": name }))
            .await
    else {
        return (None, false);
    };
    let runtime_id = model
        .runtime_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let local_only = runtime_id.is_none() && requires_local_loop(&model.model_config.provider);
    (runtime_id, local_only)
}

pub(crate) async fn profile_runtime_id<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Option<String> {
    resolve_profile_route(host, profile).await.0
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
    if default_id.is_empty() || default_id == "local" || default_id == "agent-cli" {
        return None;
    }
    Some(default_id.to_owned())
}

async fn resolve_sandbox_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) -> (Option<String>, bool) {
    if let Some(rt) = normalize_runtime(sess.runtime.as_deref()) {
        return if rt == "local" {
            (None, true)
        } else {
            (Some(rt), false)
        };
    }
    if sess.host.trim() == "local" {
        return (None, configured_default_runtime(host).await.is_some());
    }
    if let Some(rt) = normalize_runtime(room_runtime) {
        return if rt == "local" {
            (None, true)
        } else {
            (Some(rt), false)
        };
    }
    if let Some(default_rt) = configured_default_runtime(host).await {
        return (Some(default_rt), false);
    }
    (box_runtime(remote_runtime, &sess.host).map(str::to_owned), false)
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    let (profile_rt, local_only) = resolve_profile_route(host, &sess.profile).await;
    let (sandbox_rt, explicit_local) =
        resolve_sandbox_runtime(host, sess, room_runtime, remote_runtime).await;
    if let Some(runtime_id) = profile_rt.as_deref() {
        set_thread_runtime(host, &sess.id, runtime_id).await;
        let sandbox = sandbox_rt.as_deref().unwrap_or("local");
        set_session_sandbox(host, runtime_id, &sess.id, sandbox).await;
    } else if local_only || explicit_local {
        set_thread_runtime(host, &sess.id, "local").await;
    } else if let Some(runtime_id) = sandbox_rt.as_deref() {
        set_thread_runtime(host, &sess.id, runtime_id).await;
    }
}

pub(crate) async fn rebind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    let (profile_rt, local_only) = resolve_profile_route(host, &sess.profile).await;
    let (sandbox_rt, _) = resolve_sandbox_runtime(host, sess, room_runtime, remote_runtime).await;
    if let Some(runtime_id) = profile_rt.as_deref() {
        set_thread_runtime(host, &sess.id, runtime_id).await;
        let sandbox = sandbox_rt.as_deref().unwrap_or("local");
        set_session_sandbox(host, runtime_id, &sess.id, sandbox).await;
    } else if local_only {
        set_thread_runtime(host, &sess.id, "local").await;
    } else {
        let runtime_id = sandbox_rt.unwrap_or_else(|| "local".to_owned());
        set_thread_runtime(host, &sess.id, &runtime_id).await;
    }
}

async fn set_session_sandbox<H: Host + ?Sized>(
    host: &H,
    runtime_id: &str,
    session_id: &str,
    sandbox_runtime_id: &str,
) {
    let Ok(listed) = call_json::<_, _, nacho_contracts::runtime::ListRuntimesRes>(
        host,
        RUNTIMES_SERVICE,
        "list",
        &serde_json::Value::Null,
    )
    .await
    else {
        return;
    };
    let Some(target) = listed.runtimes.into_iter().find(|rt| rt.id == runtime_id) else {
        return;
    };
    let _ = host
        .call(
            &target.service,
            "set_session_sandbox",
            json!({ "session_id": session_id, "runtime_id": sandbox_runtime_id }),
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

async fn send_runtime_steer<H: Host + ?Sized>(
    host: &H,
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
    call_json::<_, _, SteerRes>(host, RUNTIMES_SERVICE, "steer", &req)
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
    if rt.value.active_turn.is_some() && profile_runtime_id(host, &sess.profile).await.is_some() {
        drop(rt);
        if !send_runtime_steer(host, &sess.id, text.to_owned(), Vec::new()).await {
            append_pending_steer(state, host, room_id, &sess.id, text).await?;
        }
        return Ok(SteerSessionRes {
            session_id: sess.id.clone(),
            queued: true,
        });
    }
    rt.value.queued_steers.push(SteerItem {
        prompt: text.to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
    });
    rt.save(host).await?;
    Ok(SteerSessionRes {
        session_id: sess.id.clone(),
        queued: true,
    })
}

async fn append_pending_steer<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    text: &str,
) -> Result<(), HostError> {
    let entry = FeedEntry {
        id: store::generate_id("evt")?,
        seq: 0,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: text.to_owned(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(session_id)],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::wake(
            session_id,
            Surface::Engine,
            ReplyChannel::none(),
        )],
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    store::append_post(host, room_id, &entry).await?;
    let _ = load_session(state, host, room_id, session_id).await?;
    Ok(())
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
    if profile_runtime_id(host, &sess.profile).await.is_none() {
        return Ok(false);
    }
    let content = {
        let rt = load_session(state, host, post.room_id, &sess.id).await?;
        let Some(pending) = rt
            .value
            .open_deliveries
            .iter()
            .find(|d| d.seq == post.seq && d.state == DeliveryState::Pending)
        else {
            return Ok(false);
        };
        let frame = input_frame_for_delivery(post.tree, &sess.id, post.entry, pending);
        render_input(&frame, &post.entry.post)
    };
    let attachments = crate::attachments::entry_attachments(post.entry).to_vec();
    if !send_runtime_steer(host, &sess.id, content, attachments).await {
        return Ok(false);
    }
    mark_delivery_taken(state, host, post.room_id, &sess.id, post.seq).await
}

async fn mark_delivery_taken<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    seq: u64,
) -> Result<bool, HostError> {
    let mut rt = load_session(state, host, room_id, session_id).await?;
    let Some(turn_id) = rt.value.active_turn.as_ref().map(|t| t.turn_id.clone()) else {
        return Ok(false);
    };
    let mut changed = false;
    for delivery in &mut rt.value.open_deliveries {
        if delivery.seq == seq && delivery.state == DeliveryState::Pending {
            delivery.state = DeliveryState::Taken;
            delivery.turn = Some(turn_id.clone());
            delivery.steered = true;
            changed = true;
        }
    }
    if changed {
        rt.save(host).await?;
    }
    Ok(changed)
}
