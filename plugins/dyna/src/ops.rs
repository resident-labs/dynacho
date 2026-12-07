use dyna_room::address::parse_address;
pub(crate) use dyna_room::api::{
    CloseSessionReq, ListRoomsRes, ListSessionsRes, PostRes, ReadFeedReq, ReadFeedTailReq,
    RoomSummary, SessionSummary, StartSessionReq,
};
#[cfg(test)]
pub(crate) use dyna_room::api::{CloseSessionRes, StartSessionRes};
use dyna_room::deliver::{DeliveryInput, Recipient};
use dyna_room::route::route_post;
use dyna_room::settle::NoticeKind;
use dyna_room::types::{
    BoxState, BoxWant, Conversation, DeliveryState, Principal, SessionId, SessionState, Surface,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::{Standing, load_session, standing};
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::ID;
use crate::models::{
    EntryDelivery, FeedEntry, RoomMeta, RoomTree, SessionBehavior, SessionRecord, SessionRuntime,
    post_entry,
};
use crate::ops_sessions::{
    StartCaller, close_session_inner, move_session_inner, start_session_inner,
};
use crate::redraw;
use crate::runtime_route;
use crate::session_meta;
use crate::store::{
    self, NS_CLIENT_POST, NS_INDEX, NS_META, NS_SESS, client_post_key, generate_id, get_kv,
    get_meta, get_room_ids, get_stored_tree, get_tree, put_kv, put_tree, room_key, sess_key,
    sess_room_key,
};

pub(crate) use crate::models::{
    CreateRoomReq, CreateRoomRes, PostInput, PostNoticeReq, PostReq,
};
#[cfg(test)]
pub(crate) use crate::models::SetSessionPausedRes;
pub(crate) use crate::ops_sessions::{
    MoveSessionReq, close_session, move_session, set_session_paused, start_session, steer_session,
};
#[cfg(test)]
pub(crate) use crate::ops_sessions::MoveSessionRes;

pub(crate) async fn create_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: CreateRoomReq,
) -> Result<CreateRoomRes, HostError> {
    let room_id = match req.id.as_deref() {
        Some(id) if id.trim() != id => {
            return Err(HostError::new(
                "invalid_args",
                "room ID cannot start or end with whitespace",
            ));
        }
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => generate_id("room")?,
    };
    let root_id = generate_id("ses")?;
    let res = write_room(state, host, &room_id, &root_id, &req).await?;
    redraw::emit_ui_updated(host, "room_created").await;
    Ok(res)
}

async fn write_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    root_id: &str,
    req: &CreateRoomReq,
) -> Result<CreateRoomRes, HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    if get_stored_tree(host, room_id).await?.is_some() {
        return Err(HostError::new("room_exists", format!("room {room_id} already exists")));
    }
    let room_runtime = runtime_route::normalize_runtime(req.runtime.as_deref());
    runtime_route::bind_session_runtime(host, root_id, None, room_runtime.as_deref()).await?;
    let now = host.now_ms();
    let meta = RoomMeta {
        id: room_id.to_owned(),
        name: req.name.clone(),
        root_session_id: root_id.to_owned(),
        folder_id: req
            .folder_id
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map_or_else(|| Some(room_id.to_owned()), |f| Some(f.to_owned())),
        runtime: room_runtime,
        repos: Vec::new(),
        paused: false,
        approval_required: req.approval_required,
        created_at_ms: now,
    };
    let root = SessionRecord {
        id: root_id.to_owned(),
        room_id: room_id.to_owned(),
        name: req.root_name.clone().unwrap_or_else(|| "root".to_owned()),
        parent: None,
        host: req.root_host.clone(),
        runtime: None,
        profile: req.root_profile.clone(),
        state: SessionState::Open,
        box_state: BoxState::Ready,
        pending_reason: None,
        box_want: BoxWant::None,
        behavior: SessionBehavior::default(),
        handler_service: None,
        handler_owner: None,
        step_budget: None,
        created_at_ms: now,
    };
    let mut tree = RoomTree::default();
    tree.sessions.insert(root_id.to_owned(), root.clone());
    let title = session_meta::root_title(&req.name, &root.name);
    session_meta::create_root(host, root_id, &title).await?;
    put_kv(host, NS_SESS, &sess_key(root_id), &SessionRuntime::default()).await?;
    put_kv(host, NS_INDEX, &sess_room_key(root_id), &room_id).await?;
    put_kv(host, NS_META, &room_key(room_id), &meta).await?;
    put_kv(host, NS_INDEX, &room_key(room_id), &room_id).await?;
    put_tree(host, room_id, &tree).await?;
    Ok(CreateRoomRes { room: meta, root_session: root })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ExecuteApprovedReq {
    #[allow(dead_code)]
    pub op_id: String,
    pub kind: String,
    pub room_id: String,
    pub actor: Principal,
    pub args: Value,
    pub requested_by: String,
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!("execute_approved requested_by '{}' is not '{ID}'", req.requested_by),
        ));
    }
    match req.kind.as_str() {
        "session.start" => {
            let mut parsed: StartSessionReq = decode(req.args)?;
            parsed.room_id = req.room_id;
            let ctx = StartCaller {
                principal: req.actor,
                pre_approved: true,
            };
            encode(&start_session_inner(state, host, ctx, parsed).await?)
        }
        "session.close" => {
            let mut parsed: CloseSessionReq = decode(req.args)?;
            parsed.room_id = req.room_id;
            encode(&close_session_inner(state, host, req.actor, parsed, true).await?)
        }
        "session.move" => {
            let mut parsed: MoveSessionReq = decode(req.args)?;
            parsed.room_id = req.room_id;
            encode(&move_session_inner(state, host, req.actor, parsed, true).await?)
        }
        other => Err(HostError::new(
            "unknown_kind",
            format!("unsupported approved kind '{other}'"),
        )),
    }
}

pub(crate) struct HandlerDelivery {
    session_id: SessionId,
    service: String,
    handler_owner: Option<String>,
    seq: u64,
}

impl HandlerDelivery {
    pub(crate) fn for_session(session: &SessionRecord, seq: u64) -> Option<Self> {
        let service = session.handler_service.as_ref().filter(|svc| !svc.is_empty())?;
        Some(Self {
            session_id: session.id.clone(),
            service: service.clone(),
            handler_owner: session.handler_owner.clone(),
            seq,
        })
    }
}

#[derive(Default)]
struct PostOptions {
    notice_kind: Option<NoticeKind>,
    immediate: bool,
    notify_only: bool,
}

pub(crate) async fn post_message<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: PostInput,
) -> Result<PostRes, HostError> {
    post_message_with_options(state, host, input, PostOptions::default()).await
}

async fn post_message_with_options<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: PostInput,
    options: PostOptions,
) -> Result<PostRes, HostError> {
    let dedup_key = input
        .req
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| client_post_key(&input.room_id, &input.from, id));
    let Some(key) = dedup_key else {
        return post_with_attachments(state, host, input, options).await;
    };
    let held = state.gate(&key).hold_owned().await;
    if let Some(prior) = get_kv::<H, PostRes>(host, NS_CLIENT_POST, &key).await? {
        drop(held);
        state.drop_gate(&key);
        return Ok(prior);
    }
    let res = post_with_attachments(state, host, input, options).await;
    if let Ok(ref ok) = res {
        put_kv(host, NS_CLIENT_POST, &key, ok).await?;
    }
    drop(held);
    state.drop_gate(&key);
    res
}

async fn post_with_attachments<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    mut input: PostInput,
    options: PostOptions,
) -> Result<PostRes, HostError> {
    let event_id = generate_id("evt")?;
    let paths = std::mem::take(&mut input.req.paths);
    let created_ids = if paths.is_empty() {
        Vec::new()
    } else {
        let session_id = input.from.session_id().ok_or_else(|| {
            HostError::new("sandbox_required", "only a session can attach sandbox paths")
        })?;
        let (attached, created_ids) = crate::attachments::attach_paths(
            state.compute_export.as_deref(),
            host,
            &input.room_id,
            session_id,
            &paths,
        )
        .await?;
        input.req.attachments.extend(attached);
        created_ids
    };
    post_message_inner(state, host, input, options, (event_id, &created_ids)).await
}

type RoutedPost = (Vec<SessionId>, Vec<HandlerDelivery>, Vec<SessionId>);

fn plan_post<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    input: &PostInput,
    event_id: &str,
    options: &PostOptions,
) -> Result<FeedEntry, HostError> {
    let tree = room_tree.tree();
    let endpoints = room_tree.endpoints();
    let from_id = input.from.session_id().unwrap_or("");
    let (recipients, mentions, has_mentions) =
        resolve_mentions(&tree, room_tree, from_id, &input.req.mentions)?;
    let dm_session = (input.surface == Surface::Dm)
        .then(|| {
            recipients
                .first()
                .map(|r| r.session.as_str())
                .or_else(|| input.from.session_id())
        })
        .flatten();
    let home =
        dm_session.map_or(Conversation::Feed, |s| Conversation::Dm { session: s.to_owned() });
    let mut deliveries = tree.deliveries(&DeliveryInput {
        event_id: event_id.to_owned(),
        seq: 0,
        from: input.from.clone(),
        surface: input.surface,
        recipients,
        has_mentions,
        home: home.clone(),
        reply_to: input.req.reply_to.clone(),
        immediate_override: options.immediate,
    });
    route_post(&tree, &endpoints, &input.from, &mut deliveries)
        .map_err(|err| HostError::new("chain_refusal", err.to_string()))?;
    if options.notify_only {
        for delivery in &mut deliveries {
            delivery.wake = false;
        }
    }
    let mut entry = post_entry(event_id, input, (home, mentions), deliveries, host.now_ms());
    entry.notice_kind = options.notice_kind.clone();
    Ok(entry)
}

async fn route_deliveries<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    entry: &FeedEntry,
    seq: u64,
) -> Result<RoutedPost, HostError> {
    let mut to_wake = Vec::new();
    let mut handler_deliveries = Vec::new();
    let mut delivered_to = Vec::new();
    for delivery in &entry.deliveries {
        let Some(target_id) = delivery.to.session_id() else {
            continue;
        };
        let rt = standing(host, target_id).await?;
        route_delivery_target(
            room_tree.sessions.get(target_id),
            (target_id, seq),
            delivery,
            &rt,
            (&mut to_wake, &mut handler_deliveries),
        );
        delivered_to.push(target_id.to_owned());
    }
    Ok((to_wake, handler_deliveries, delivered_to))
}

async fn post_message_inner<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    input: PostInput,
    options: PostOptions,
    (event_id, created_ids): (String, &[String]),
) -> Result<PostRes, HostError> {
    let (paused, entry, seq, routed) = {
        let _room = state.gate(&room_key(&input.room_id)).hold_owned().await;
        let prepared = prepare_post_entry(host, &input, &event_id, &options).await;
        let (meta, room_tree, entry) = match prepared {
            Ok(parts) => parts,
            Err(err) => {
                drop(_room);
                crate::attachments::delete_attachments(host, created_ids).await;
                return Err(err);
            }
        };
        let seq = store::append_post(host, &input.room_id, &entry).await?;
        let routed = route_deliveries(host, &room_tree, &entry, seq).await?;
        (meta.paused, entry, seq, routed)
    };
    let (to_wake, handler_deliveries, delivered_to) = routed;
    for delivery in handler_deliveries {
        let _ = deliver_handler_post(
            state,
            host,
            (&input.room_id, &entry),
            &input.req.mentions,
            delivery,
        )
        .await;
    }
    if !paused {
        for target in to_wake {
            host.spawn_wake(input.room_id.clone(), target);
        }
    }
    redraw::emit_ui_updated(host, "post_created").await;
    Ok(PostRes {
        event_id,
        seq,
        delivered_to,
        attachments: entry.attachments,
    })
}

async fn prepare_post_entry<H: Host + ?Sized>(
    host: &H,
    input: &PostInput,
    event_id: &str,
    options: &PostOptions,
) -> Result<(RoomMeta, RoomTree, FeedEntry), HostError> {
    let meta = load_meta(host, &input.room_id).await?;
    let room_tree = load_tree(host, &input.room_id).await?;
    refuse_closed_sender(&room_tree, &input.from)?;
    let entry = plan_post(host, &room_tree, input, event_id, options)?;
    Ok((meta, room_tree, entry))
}

fn refuse_closed_sender(room_tree: &RoomTree, from: &Principal) -> Result<(), HostError> {
    let Some(session_id) = from.session_id() else {
        return Ok(());
    };
    if room_tree
        .sessions
        .get(session_id)
        .is_some_and(|session| session.state == SessionState::Closed)
    {
        return Err(HostError::new(
            "session_closed",
            "a closed session cannot post",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandlerDeliveryOutcome {
    Delivered,
    Declined,
    Unavailable,
}

#[derive(Deserialize)]
struct HandlerDeliveryReply {
    #[serde(default)]
    delivered: Option<bool>,
    #[serde(default)]
    outcome: Option<HandlerDeliveryOutcome>,
}

pub(crate) async fn deliver_handler_post<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    post: (&str, &FeedEntry),
    mentions: &[String],
    delivery: HandlerDelivery,
) -> HandlerDeliveryOutcome {
    let (room_id, entry) = post;
    let payload = json!({
        "room_id": room_id,
        "session_id": delivery.session_id,
        "event_id": entry.id,
        "from": entry.from,
        "text": entry.post.text,
        "mentions": mentions,
        "handler_owner": delivery.handler_owner,
    });
    let outcome = match host.call(&delivery.service, "deliver_post", payload).await {
        Ok(val) => match serde_json::from_value::<HandlerDeliveryReply>(val) {
            Ok(HandlerDeliveryReply {
                outcome: Some(outcome),
                ..
            }) => outcome,
            Ok(HandlerDeliveryReply {
                delivered: Some(true),
                outcome: None,
            }) => HandlerDeliveryOutcome::Delivered,
            Ok(HandlerDeliveryReply {
                delivered: Some(false),
                outcome: None,
            }) => HandlerDeliveryOutcome::Declined,
            _ => HandlerDeliveryOutcome::Unavailable,
        },
        Err(_) => HandlerDeliveryOutcome::Unavailable,
    };
    if outcome == HandlerDeliveryOutcome::Delivered {
        let _ = mark_delivery_read(state, host, (room_id, &delivery.session_id), delivery.seq).await;
    }
    outcome
}

async fn mark_delivery_read<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    ids: (&str, &str),
    seq: u64,
) -> Result<(), HostError> {
    let (room_id, session_id) = ids;
    let mut rt = load_session(state, host, room_id, session_id).await?;
    let mut changed = false;
    for d in &mut rt.value.open_deliveries {
        if d.seq == seq && d.state == DeliveryState::Pending {
            d.state = DeliveryState::Read;
            changed = true;
        }
    }
    if changed {
        rt.save(host).await?;
    }
    Ok(())
}

type PostRouteAcc<'a> = (&'a mut Vec<SessionId>, &'a mut Vec<HandlerDelivery>);

fn route_delivery_target(
    sess: Option<&SessionRecord>,
    at: (&str, u64),
    delivery: &EntryDelivery,
    rt: &Standing,
    acc: PostRouteAcc<'_>,
) {
    let (target_id, seq) = at;
    let (to_wake, handler_deliveries) = acc;
    if let Some(handler) = sess.and_then(|rec| HandlerDelivery::for_session(rec, seq)) {
        handler_deliveries.push(handler);
        return;
    }
    if !delivery.wake || rt.paused {
        return;
    }
    if !to_wake.iter().any(|id| id == target_id) {
        to_wake.push(target_id.to_owned());
    }
}

pub(crate) async fn get_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomMeta, HostError> {
    load_meta(host, room_id).await
}

pub(crate) async fn list_rooms<H: Host + ?Sized>(host: &H) -> Result<ListRoomsRes, HostError> {
    let ids = get_room_ids(host).await?;
    let mut rooms = Vec::with_capacity(ids.len());
    for id in ids {
        if get_stored_tree(host, &id).await?.is_none() {
            continue;
        }
        if let Some(meta) = get_meta(host, &id).await? {
            rooms.push(RoomSummary {
                feed_head: store::feed_head(host, &id).await?,
                id: meta.id,
                name: meta.name,
                paused: meta.paused,
                runtime: meta.runtime,
            });
        }
    }
    Ok(ListRoomsRes { rooms })
}

pub(crate) async fn post_notice<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: PostNoticeReq,
) -> Result<PostRes, HostError> {
    post_notice_with_wake(state, host, req, true).await
}

pub(crate) async fn post_notice_with_wake<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: PostNoticeReq,
    wake: bool,
) -> Result<PostRes, HostError> {
    let mentions = match req.target_session_id {
        Some(target) if !target.is_empty() => {
            let room_tree = load_tree(host, &req.room_id).await?;
            let mention = room_tree
                .sessions
                .get(&target)
                .map(|s| s.name.clone())
                .unwrap_or(target);
            vec![mention]
        }
        _ => Vec::new(),
    };
    let input = PostInput {
        room_id: req.room_id,
        from: Principal::Engine,
        surface: Surface::Engine,
        req: PostReq {
            text: req.text,
            mentions,
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: req.client_id,
            paths: Vec::new(),
            attachments: req.attachments,
        },
    };
    let options = PostOptions {
        notice_kind: req.notice_kind,
        immediate: req.immediate,
        notify_only: !wake,
    };
    post_message_with_options(state, host, input, options).await
}

pub(crate) async fn list_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<ListSessionsRes, HostError> {
    let room_tree = load_tree(host, room_id).await?;
    let tree = room_tree.tree();
    let mut sessions = Vec::with_capacity(room_tree.sessions.len());
    for session in room_tree.sessions.values() {
        let standing = standing(host, &session.id).await?;
        let deferred = standing
            .deferred
            .map(|wait| dyna_room::api::SessionDeferred {
                provider_id: wait.provider_id,
                model: wait.model,
                retry_at_ms: wait.retry_at_ms,
            });
        sessions.push(SessionSummary {
            depth: tree.depth(&session.id),
            busy: standing.busy,
            session: session.clone(),
            deferred,
        });
    }
    Ok(ListSessionsRes {
        room_id: room_id.to_owned(),
        sessions,
    })
}

fn resolve_mentions(
    tree: &dyna_room::tree::Tree,
    room_tree: &RoomTree,
    from_id: &str,
    raw_mentions: &[String],
) -> Result<(Vec<Recipient>, Vec<Principal>, bool), HostError> {
    let names = room_tree.name_map();
    let mut recipients = Vec::new();
    let mut principals = Vec::new();
    let has_mentions = !raw_mentions.is_empty();
    for raw in raw_mentions {
        let normalized = if raw.starts_with('@') {
            raw.clone()
        } else {
            format!("@{raw}")
        };
        let addr = parse_address(&normalized)
            .map_err(|_| HostError::new("invalid_address", format!("invalid mention '{raw}'")))?;
        let (ids, is_group) = tree.resolve(from_id, &addr, &names);
        for id in ids {
            principals.push(Principal::session(id.clone()));
            recipients.push(Recipient {
                session: id,
                explicit: !is_group,
            });
        }
    }
    Ok((recipients, principals, has_mentions))
}

pub(crate) fn resolve_session_id(room_tree: &RoomTree, id_or_name: &str) -> Option<SessionId> {
    if room_tree.sessions.contains_key(id_or_name) {
        return Some(id_or_name.to_owned());
    }
    room_tree
        .sessions
        .values()
        .find(|s| s.state != SessionState::Closed && s.name == id_or_name)
        .map(|s| s.id.clone())
}

pub(crate) async fn load_meta<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomMeta, HostError> {
    get_meta(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("room '{room_id}' not found")))
}

pub(crate) async fn load_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomTree, HostError> {
    get_tree(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("room '{room_id}' not found")))
}
