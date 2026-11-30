use std::collections::{BTreeMap, HashSet};

use dyna_room::address::parse_address;
use dyna_room::deliver::{DeliveryInput, Recipient};
use dyna_room::render::render_session_started;
use dyna_room::route::{DroppedNotice, drop_undelivered, route_post};
use dyna_room::types::{
    BoxState, BoxWant, Conversation, Delivery, DeliveryState, PostCreated, Principal, ReplyChannel,
    ReplyKind, SessionId, SessionState, Surface,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{RoomsState, check_approval};
use crate::host::{Host, HostError, decode, encode};
use crate::link::{self, LinkMintRes, LinkRevokeRes};
use crate::manifest::{ID, TOPIC_SESSION_CLOSED};
use crate::models::{FeedEntry, RoomMeta, RoomTree, SessionBehavior, SessionRecord, SteerItem};
use crate::resp;
use crate::ui;
use crate::store::{
    self, MAX_CAS_ATTEMPTS, NS_INDEX, NS_META, NS_SESS, NS_TREE, cas_exhausted, commit_batch,
    generate_id, get_meta, get_room_ids, get_sess, get_tree, is_cas_conflict, put_op, room_key,
    sess_key, sess_room_key,
};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CreateRoomReq {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub root_name: Option<String>,
    #[serde(default)]
    pub root_profile: String,
    #[serde(default)]
    pub root_host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CreateRoomRes {
    pub room: RoomMeta,
    pub root_session: SessionRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StartSessionReq {
    pub room_id: String,
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub done_when: String,
    #[serde(default)]
    pub brief: String,
    #[serde(flatten)]
    pub behavior: SessionBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_budget: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StartSessionRes {
    pub session: SessionRecord,
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CloseSessionReq {
    pub room_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CloseSessionRes {
    pub closed: Vec<SessionId>,
    pub dropped_deliveries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MoveSessionReq {
    pub room_id: String,
    pub session_id: String,
    pub new_parent: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MoveSessionRes {
    pub session_id: SessionId,
    pub parent: SessionId,
    pub depth: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PostReq {
    pub text: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reply_to: String,
    #[serde(default)]
    pub end_turn: bool,
}

pub(crate) struct PostInput {
    pub room_id: String,
    pub from: Principal,
    pub surface: Surface,
    pub req: PostReq,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PostRes {
    pub event_id: String,
    pub seq: u64,
    pub delivered_to: Vec<SessionId>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetPausedReq {
    pub room_id: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SteerSessionReq {
    pub room_id: String,
    pub session_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SteerSessionRes {
    pub session_id: SessionId,
    pub queued: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetSessionPausedReq {
    pub room_id: String,
    pub session_id: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SetSessionPausedRes {
    pub session_id: SessionId,
    pub paused: bool,
    pub resumed: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MintTokenReq {
    pub room_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RevokeTokenReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReadFeedReq {
    pub room_id: String,
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoomSummary {
    pub id: String,
    pub name: String,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ListRoomsRes {
    pub rooms: Vec<RoomSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PostNoticeReq {
    pub room_id: String,
    #[serde(default)]
    pub target_session_id: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionSummary {
    pub session: SessionRecord,
    pub depth: usize,
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ListSessionsRes {
    pub room_id: String,
    pub sessions: Vec<SessionSummary>,
}

pub(crate) async fn create_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: CreateRoomReq,
) -> Result<CreateRoomRes, HostError> {
    let room_id = match req.id.as_deref() {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => generate_id("room")?,
    };
    let root_id = generate_id("ses")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_create_room(host, &room_id, &root_id, &req).await {
            Ok(res) => {
                assign_sharedfs(host, &res.root_session.id, res.room.folder_id.as_deref()).await;
                bind_remote_runtime(
                    host,
                    &res.root_session.id,
                    &res.root_session.host,
                    state.config.remote_runtime.as_deref(),
                )
                .await;
                ui::emit_ui_updated(host, "room_created").await;
                return Ok(res);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("create_room"))
}

async fn try_create_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    root_id: &str,
    req: &CreateRoomReq,
) -> Result<CreateRoomRes, HostError> {
    if get_meta(host, room_id).await?.is_some() {
        return Err(HostError::new(
            "room_exists",
            format!("room {room_id} already exists"),
        ));
    }
    let now = host.now_ms();
    let meta = RoomMeta {
        id: room_id.to_owned(),
        name: req.name.clone(),
        root_session_id: root_id.to_owned(),
        folder_id: req.folder_id.clone(),
        paused: false,
        approval_required: req.approval_required,
        feed_seq: 0,
        created_at_ms: now,
    };
    let root = SessionRecord {
        id: root_id.to_owned(),
        room_id: room_id.to_owned(),
        name: req.root_name.clone().unwrap_or_else(|| "root".to_owned()),
        parent: None,
        host: req.root_host.clone(),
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
    let mut rooms = get_room_ids(host).await?;
    rooms.value.push(room_id.to_owned());
    let ops = vec![
        put_op(NS_META, room_key(room_id), &meta, Some(0))?,
        put_op(NS_TREE, room_key(room_id), &tree, Some(0))?,
        put_op(NS_SESS, sess_key(root_id), &crate::models::SessionRuntime::default(), Some(0))?,
        put_op(NS_INDEX, sess_room_key(root_id), &room_id.to_owned(), Some(0))?,
        put_op(NS_INDEX, "rooms".to_owned(), &rooms.value, Some(rooms.version))?,
    ];
    commit_batch(host, ops).await?;
    Ok(CreateRoomRes {
        room: meta,
        root_session: root,
    })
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
                plugin: None,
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

struct StartCaller<'a> {
    principal: Principal,
    plugin: Option<&'a str>,
    pre_approved: bool,
}

pub(crate) async fn start_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    handler_caller: Option<&str>,
    req: StartSessionReq,
) -> Result<StartSessionRes, HostError> {
    let ctx = StartCaller {
        principal: caller,
        plugin: handler_caller,
        pre_approved: false,
    };
    start_session_inner(state, host, ctx, req).await
}

async fn start_session_inner<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: StartCaller<'_>,
    req: StartSessionReq,
) -> Result<StartSessionRes, HostError> {
    let initial_meta = load_meta(host, &req.room_id).await?;
    if !caller.pre_approved
        && !matches!(caller.principal, Principal::Owner)
        && initial_meta.value.approval_required
    {
        check_approval(
            host,
            "session.start",
            &req.room_id,
            &caller.principal,
            encode(&req)?,
        )
        .await?;
    }
    let handler = resolve_handler_owner(req.handler_service.as_deref(), caller.plugin)?;
    let session_id = generate_id("ses")?;
    let brief_event_id = generate_id("evt")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let start_ids = (session_id.as_str(), brief_event_id.as_str(), &handler);
        match try_start_session(host, &caller.principal, &req, start_ids).await {
            Ok((res, folder_id, should_wake)) => {
                if let Some(parent_id) = res.session.parent.as_deref() {
                    resp::hold_child(host, parent_id, &res.session.id, &res.session.name).await?;
                }
                assign_sharedfs(host, &res.session.id, folder_id.as_deref()).await;
                bind_remote_runtime(
                    host,
                    &res.session.id,
                    &res.session.host,
                    state.config.remote_runtime.as_deref(),
                )
                .await;
                if should_wake {
                    let _ = host.spawn_wake(req.room_id, res.session.id.clone());
                }
                ui::emit_ui_updated(host, "session_started").await;
                return Ok(res);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("start_session"))
}

fn resolve_handler_owner(
    handler_service: Option<&str>,
    caller_plugin: Option<&str>,
) -> Result<(Option<String>, Option<String>), HostError> {
    let svc = handler_service
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(svc) = svc else {
        return Ok((None, None));
    };
    let owner = caller_plugin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            HostError::new(
                "forbidden",
                "handler_service requires a creating caller plugin",
            )
        })?;
    Ok((Some(svc), Some(owner)))
}

type StartIds<'a> = (&'a str, &'a str, &'a (Option<String>, Option<String>));

async fn try_start_session<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &StartSessionReq,
    ids: StartIds<'_>,
) -> Result<(StartSessionRes, Option<String>, bool), HostError> {
    let (session_id, brief_event_id, handler) = ids;
    let mut meta_v = load_meta(host, &req.room_id).await?;
    let mut tree_v = load_tree(host, &req.room_id).await?;
    let parent_id = resolve_parent(&tree_v.value, caller, req.parent.as_deref())?;
    ensure_unique_name(&tree_v.value, &req.name)?;
    let now = host.now_ms();
    let record = build_session_record(session_id, parent_id, req, handler, now);
    tree_v.value.sessions.insert(session_id.to_owned(), record.clone());
    let depth = tree_v.value.tree().depth(session_id);
    let mut runtime = crate::models::SessionRuntime {
        last_activity_ms: now,
        box_changed_ms: now,
        ..Default::default()
    };
    let brief_text = render_session_started(&req.goal, &req.done_when, &req.brief);
    let mut ops = Vec::new();
    let should_wake = if !brief_text.is_empty() && !record.has_handler() {
        let brief = StartBrief {
            event_id: brief_event_id,
            session_id,
            caller,
            text: brief_text,
        };
        enqueue_start_brief(host, &mut meta_v, &mut runtime, brief).await?;
        ops.push(put_op(NS_META, room_key(&req.room_id), &meta_v.value, Some(meta_v.version))?);
        !meta_v.value.paused
    } else {
        false
    };
    ops.push(put_op(NS_TREE, room_key(&req.room_id), &tree_v.value, Some(tree_v.version))?);
    ops.push(put_op(NS_SESS, sess_key(session_id), &runtime, Some(0))?);
    ops.push(put_op(NS_INDEX, sess_room_key(session_id), &req.room_id, Some(0))?);
    commit_batch(host, ops).await?;
    Ok((
        StartSessionRes {
            session: record,
            depth,
        },
        meta_v.value.folder_id,
        should_wake,
    ))
}

async fn assign_sharedfs<H: Host + ?Sized>(host: &H, session_id: &str, folder_id: Option<&str>) {
    let Some(folder_id) = folder_id.filter(|f| !f.is_empty()) else {
        return;
    };
    let _ = host
        .call(
            "service.dyna_sharedfs",
            "assign",
            json!({ "session_id": session_id, "folder_id": folder_id }),
        )
        .await;
}

const ROOMS_CLIENT_WASM_PATH: &str = "/usr/local/lib/dynacho/dyna_rooms_client.wasm";

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CustomizeBoxReq {
    pub session_id: String,
    #[serde(default)]
    pub host_id: String,
}

pub(crate) async fn register_box_customizer<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let Some(runtime_id) = state
        .config
        .remote_runtime
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return;
    };
    let service = format!("service.runtime.{runtime_id}");
    let _ = host
        .call(
            &service,
            "register_customizer",
            json!({
                "service": crate::manifest::SERVICE,
                "method": "customize_box",
            }),
        )
        .await;
}

pub(crate) async fn unregister_box_customizer<H: Host + ?Sized>(state: &RoomsState, host: &H) {
    let Some(runtime_id) = state
        .config
        .remote_runtime
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return;
    };
    let service = format!("service.runtime.{runtime_id}");
    let _ = host
        .call(
            &service,
            "unregister_customizer",
            json!({
                "service": crate::manifest::SERVICE,
                "method": "customize_box",
            }),
        )
        .await;
}

pub(crate) async fn customize_box<H: Host + ?Sized>(
    host: &H,
    req: CustomizeBoxReq,
) -> Result<Value, HostError> {
    let _ = &req.host_id;
    let Some(room_id) = store::get_session_room(host, &req.session_id).await? else {
        return Ok(json!({}));
    };
    let minted = link::mint_token(host, &room_id, &req.session_id).await?;
    Ok(json!({
        "reverse_forwards": [{
            "name": "dyna_link",
            "local_addr": minted.url,
        }],
        "plugins": [{
            "wasm_path": ROOMS_CLIENT_WASM_PATH,
            "configure_service": "service.dyna_rooms_client",
            "configure_method": "configure",
            "configure_payload": {
                "bridge_url": "{{forward:dyna_link}}",
                "token": minted.token,
                "room_id": room_id,
                "session_id": req.session_id,
            }
        }]
    }))
}

async fn bind_remote_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    host_name: &str,
    remote_runtime: Option<&str>,
) {
    let trimmed = host_name.trim();
    if trimmed.is_empty() || trimmed == "local" {
        return;
    }
    let Some(runtime_id) = remote_runtime.map(str::trim).filter(|r| !r.is_empty()) else {
        return;
    };
    let _ = host
        .call(
            nacho_contracts::services::RUNTIMES,
            "set_thread_runtime",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await;
}

fn resolve_parent(
    room_tree: &RoomTree,
    caller: &Principal,
    requested: Option<&str>,
) -> Result<SessionId, HostError> {
    let resolved =
        requested.map(|p| resolve_session_id(room_tree, p).unwrap_or_else(|| p.to_owned()));
    room_tree
        .tree()
        .parent_for(caller, resolved.as_deref())
        .map_err(|err| HostError::new("tree_error", err.to_string()))
}

fn build_session_record(
    session_id: &str,
    parent_id: SessionId,
    req: &StartSessionReq,
    handler: &(Option<String>, Option<String>),
    now: i64,
) -> SessionRecord {
    SessionRecord {
        id: session_id.to_owned(),
        room_id: req.room_id.clone(),
        name: req.name.clone(),
        parent: Some(parent_id),
        host: req.host.clone(),
        profile: req.profile.clone(),
        state: SessionState::Open,
        box_state: BoxState::Ready,
        pending_reason: None,
        box_want: BoxWant::None,
        behavior: req.behavior.clone(),
        handler_service: handler.0.clone(),
        handler_owner: handler.1.clone(),
        step_budget: req.step_budget,
        created_at_ms: now,
    }
}

struct StartBrief<'a> {
    event_id: &'a str,
    session_id: &'a str,
    caller: &'a Principal,
    text: String,
}

async fn enqueue_start_brief<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<RoomMeta>,
    runtime: &mut crate::models::SessionRuntime,
    brief: StartBrief<'_>,
) -> Result<(), HostError> {
    let entry = FeedEntry {
        id: brief.event_id.to_owned(),
        seq: meta_v.value.feed_seq + 1,
        from: brief.caller.clone(),
        surface: Surface::Session,
        post: PostCreated {
            text: brief.text,
            home: Conversation::Feed,
            mentions: vec![Principal::session(brief.session_id.to_owned())],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
        },
        created_at_ms: host.now_ms(),
    };
    let room_id = meta_v.value.id.clone();
    let seq = store::append_feed_reconciling(host, &room_id, meta_v, &entry).await?;
    runtime.open_deliveries.push(Delivery {
        seq,
        to: Principal::session(brief.session_id.to_owned()),
        surface: Surface::Session,
        reply: ReplyChannel {
            kind: ReplyKind::Final,
            target: Some(brief.caller.clone()),
            home: Conversation::Feed,
            reply_to: String::new(),
        },
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
        steered: false,
    });
    Ok(())
}

pub(crate) async fn close_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: CloseSessionReq,
) -> Result<CloseSessionRes, HostError> {
    close_session_inner(state, host, caller, req, false).await
}

async fn close_session_inner<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    caller: Principal,
    req: CloseSessionReq,
    pre_approved: bool,
) -> Result<CloseSessionRes, HostError> {
    let notice_seed = generate_id("evt")?;
    let mut approved = pre_approved || matches!(caller, Principal::Owner);
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_close_session(host, &caller, &req, &notice_seed, &mut approved).await {
            Ok((res, paused, to_wake, to_steer)) => {
                for id in &res.closed {
                    let _ = link::revoke_session(host, id).await;
                }
                let _ = host
                    .emit(
                        TOPIC_SESSION_CLOSED,
                        json!({ "room_id": &req.room_id, "closed": &res.closed }),
                    )
                    .await;
                if !paused {
                    dispatch_wakes(host, &req.room_id, to_wake, to_steer);
                }
                ui::emit_ui_updated(host, "session_closed").await;
                return Ok(res);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("close_session"))
}

type CloseOutcome = (CloseSessionRes, bool, Vec<SessionId>, Vec<SessionId>);

async fn try_close_session<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &CloseSessionReq,
    notice_seed: &str,
    approved: &mut bool,
) -> Result<CloseOutcome, HostError> {
    let mut meta_v = load_meta(host, &req.room_id).await?;
    let mut tree_v = load_tree(host, &req.room_id).await?;
    let target_id = resolve_session_id(&tree_v.value, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let tree = tree_v.value.tree();
    if !tree.can_manage(caller, &target_id) {
        return Err(HostError::new("forbidden", "caller cannot manage target session"));
    }
    let order = tree
        .close_order(&target_id)
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    let mut runtimes = BTreeMap::new();
    let mut has_active_work = false;
    for id in &order {
        let rt = get_sess(host, id).await?;
        let holds = resp::list_holds(host, id).await?;
        if rt.value.active_turn.is_some() || !holds.is_empty() {
            has_active_work = true;
        }
        runtimes.insert(id.clone(), rt);
    }
    if !*approved && (meta_v.value.approval_required || has_active_work) {
        check_approval(host, "session.close", &req.room_id, caller, encode(req)?).await?;
        *approved = true;
    }
    hand_up_close_holds(host, &tree_v.value, &order).await?;
    let (mut ops, dropped_total, notices) =
        build_close_ops(&req.room_id, &mut tree_v, &order, runtimes)?;
    let (mut to_wake, mut to_steer) =
        queue_dropped_notices(host, &mut meta_v, notices, notice_seed, &mut ops).await?;
    to_wake.retain(|id| !tree_v.value.sessions.get(id).is_some_and(SessionRecord::has_handler));
    to_steer.retain(|id| !tree_v.value.sessions.get(id).is_some_and(SessionRecord::has_handler));
    commit_batch(host, ops).await?;
    Ok((
        CloseSessionRes {
            closed: order,
            dropped_deliveries: dropped_total,
        },
        meta_v.value.paused,
        to_wake,
        to_steer,
    ))
}

async fn hand_up_close_holds<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    order: &[SessionId],
) -> Result<(), HostError> {
    let mut released: Vec<(String, String, String)> = Vec::new();
    for id in order {
        let Some(sess) = room_tree.sessions.get(id) else {
            continue;
        };
        let Some(parent_id) = sess.parent.as_deref() else {
            continue;
        };
        if let Err(err) = resp::transfer_all(host, id, parent_id).await {
            for (p, c, name) in released {
                let _ = resp::hold_child(host, &p, &c, &name).await;
            }
            return Err(err);
        }
        resp::release_child(host, parent_id, id).await?;
        released.push((parent_id.to_owned(), id.clone(), sess.name.clone()));
    }
    Ok(())
}

fn build_close_ops(
    room_id: &str,
    tree_v: &mut store::Versioned<RoomTree>,
    order: &[SessionId],
    mut runtimes: BTreeMap<SessionId, store::Versioned<crate::models::SessionRuntime>>,
) -> Result<(Vec<nacho_contracts::storage::KvBatchOp>, usize, Vec<DroppedNotice>), HostError> {
    let tree = tree_v.value.tree();
    for id in order {
        if let Some(rec) = tree_v.value.sessions.get_mut(id) {
            rec.state = SessionState::Closed;
        }
    }
    let endpoints = tree_v.value.endpoints();
    let mut dropped_total = 0usize;
    let mut notices = Vec::new();
    let mut ops = Vec::new();
    for id in order {
        if let Some(mut rt) = runtimes.remove(id) {
            let dropped = drop_undelivered(
                &tree,
                &endpoints,
                id,
                &mut rt.value.open_deliveries,
                &HashSet::new(),
            );
            dropped_total += dropped.dropped_count;
            if let Some(notice) = dropped.notify {
                notices.push(notice);
            }
            rt.value.active_turn = None;
            ops.push(put_op(NS_SESS, sess_key(id), &rt.value, Some(rt.version))?);
        }
    }
    ops.push(put_op(
        NS_TREE,
        room_key(room_id),
        &tree_v.value,
        Some(tree_v.version),
    )?);
    Ok((ops, dropped_total, notices))
}

async fn queue_dropped_notices<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<RoomMeta>,
    notices: Vec<DroppedNotice>,
    notice_seed: &str,
    ops: &mut Vec<nacho_contracts::storage::KvBatchOp>,
) -> Result<(Vec<SessionId>, Vec<SessionId>), HostError> {
    if notices.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut targets: BTreeMap<SessionId, store::Versioned<crate::models::SessionRuntime>> =
        BTreeMap::new();
    let mut to_wake = Vec::new();
    let mut to_steer = Vec::new();
    for (idx, notice) in notices.iter().enumerate() {
        let entry = dropped_notice_entry(
            &format!("{notice_seed}_{idx}"),
            notice,
            meta_v.value.feed_seq + 1,
            host.now_ms(),
        );
        let room_id = meta_v.value.id.clone();
    let seq = store::append_feed_reconciling(host, &room_id, meta_v, &entry).await?;
        if !targets.contains_key(&notice.to) {
            targets.insert(notice.to.clone(), get_sess(host, &notice.to).await?);
        }
        if let Some(rt) = targets.get_mut(&notice.to) {
            rt.value.open_deliveries.push(engine_delivery(&notice.to, seq));
            if rt.value.active_turn.is_none() && !to_wake.contains(&notice.to) {
                to_wake.push(notice.to.clone());
            } else if rt.value.active_turn.is_some() && !to_steer.contains(&notice.to) {
                to_steer.push(notice.to.clone());
            }
        }
    }
    ops.push(put_op(
        NS_META,
        room_key(&meta_v.value.id),
        &meta_v.value,
        Some(meta_v.version),
    )?);
    for (sid, rt) in targets {
        ops.push(put_op(NS_SESS, sess_key(&sid), &rt.value, Some(rt.version))?);
    }
    Ok((to_wake, to_steer))
}

fn dropped_notice_entry(id: &str, notice: &DroppedNotice, seq: u64, now_ms: i64) -> FeedEntry {
    FeedEntry {
        id: id.to_owned(),
        seq,
        from: Principal::Engine,
        surface: Surface::Engine,
        post: PostCreated {
            text: notice.text.clone(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(notice.to.clone())],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
        },
        created_at_ms: now_ms,
    }
}

fn engine_delivery(to: &str, seq: u64) -> Delivery {
    Delivery {
        seq,
        to: Principal::session(to),
        surface: Surface::Engine,
        reply: ReplyChannel::none(),
        wake: true,
        state: DeliveryState::Pending,
        turn: None,
        queue: None,
        meant_for: None,
        why: String::new(),
        steered: false,
    }
}

pub(crate) async fn move_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: MoveSessionReq,
) -> Result<MoveSessionRes, HostError> {
    move_session_inner(state, host, caller, req, false).await
}

async fn move_session_inner<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    caller: Principal,
    req: MoveSessionReq,
    pre_approved: bool,
) -> Result<MoveSessionRes, HostError> {
    let initial_meta = load_meta(host, &req.room_id).await?;
    if !pre_approved && !matches!(caller, Principal::Owner) && initial_meta.value.approval_required {
        check_approval(host, "session.move", &req.room_id, &caller, encode(&req)?).await?;
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_move_session(host, &caller, &req).await {
            Ok((res, old_parent, name)) => {
                if old_parent.as_deref() != Some(res.parent.as_str()) {
                    if let Some(old) = old_parent.as_deref() {
                        resp::release_child(host, old, &res.session_id).await?;
                    }
                    resp::hold_child(host, &res.parent, &res.session_id, &name).await?;
                }
                ui::emit_ui_updated(host, "session_moved").await;
                return Ok(res);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("move_session"))
}

async fn try_move_session<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &MoveSessionReq,
) -> Result<(MoveSessionRes, Option<SessionId>, String), HostError> {
    let mut tree_v = load_tree(host, &req.room_id).await?;
    let session_id = resolve_session_id(&tree_v.value, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let parent_id = resolve_session_id(&tree_v.value, &req.new_parent)
        .ok_or_else(|| HostError::new("not_found", "new parent not found"))?;
    let tree = tree_v.value.tree();
    if !tree.can_manage(caller, &session_id) {
        return Err(HostError::new("forbidden", "caller cannot manage target session"));
    }
    tree.parent_for(caller, Some(&parent_id))
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    tree.check_move(&session_id, &parent_id)
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    let mut old_parent = None;
    let mut name = session_id.clone();
    if let Some(rec) = tree_v.value.sessions.get_mut(&session_id) {
        old_parent = rec.parent.clone();
        name = rec.name.clone();
        rec.parent = Some(parent_id.clone());
    }
    let depth = tree_v.value.tree().depth(&session_id);
    let ops = vec![put_op(
        NS_TREE,
        room_key(&req.room_id),
        &tree_v.value,
        Some(tree_v.version),
    )?];
    commit_batch(host, ops).await?;
    Ok((
        MoveSessionRes {
            session_id,
            parent: parent_id,
            depth,
        },
        old_parent,
        name,
    ))
}

struct HandlerDelivery {
    session_id: SessionId,
    service: String,
    handler_owner: Option<String>,
    seq: u64,
}

struct PostOutcome {
    res: PostRes,
    paused: bool,
    to_wake: Vec<SessionId>,
    to_steer: Vec<SessionId>,
    handler_deliveries: Vec<HandlerDelivery>,
}

pub(crate) async fn post_message<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    input: PostInput,
) -> Result<PostRes, HostError> {
    let event_id = generate_id("evt")?;
    let mut appended_seq = None;
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_post_message(host, &input, &event_id, &mut appended_seq).await {
            Ok(outcome) => {
                deliver_handler_posts(host, &input, &event_id, outcome.handler_deliveries).await;
                if !outcome.paused {
                    dispatch_wakes(host, &input.room_id, outcome.to_wake, outcome.to_steer);
                }
                ui::emit_ui_updated(host, "post_created").await;
                return Ok(outcome.res);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("post_message"))
}

async fn try_post_message<H: Host + ?Sized>(
    host: &H,
    input: &PostInput,
    event_id: &str,
    appended_seq: &mut Option<u64>,
) -> Result<PostOutcome, HostError> {
    let mut meta_v = load_meta(host, &input.room_id).await?;
    let tree_v = load_tree(host, &input.room_id).await?;
    let tree = tree_v.value.tree();
    let endpoints = tree_v.value.endpoints();
    let from_id = input.from.session_id().unwrap_or("");
    let (recipients, mentions, has_mentions) =
        resolve_mentions(&tree, &tree_v.value, from_id, &input.req.mentions)?;
    let next_seq = appended_seq.unwrap_or(meta_v.value.feed_seq + 1);
    let mut deliveries = tree.deliveries(&DeliveryInput {
        event_id: event_id.to_owned(),
        seq: next_seq,
        from: input.from.clone(),
        surface: input.surface,
        recipients,
        has_mentions,
        home: Conversation::Feed,
        reply_to: input.req.reply_to.clone(),
    });
    route_post(&tree, &endpoints, &input.from, &mut deliveries)
        .map_err(|err| HostError::new("chain_refusal", err.to_string()))?;
    let seq = append_post_feed(host, &mut meta_v, input, (event_id, next_seq, mentions), appended_seq).await?;
    for d in &mut deliveries {
        d.seq = seq;
    }
    let ctx = PostContext {
        meta_v: &meta_v,
        room_tree: &tree_v.value,
        input,
        event_id,
    };
    let batch = build_post_batch(host, &ctx, deliveries).await?;
    commit_batch(host, batch.ops).await?;
    Ok(PostOutcome {
        res: PostRes {
            event_id: event_id.to_owned(),
            seq,
            delivered_to: batch.delivered_to,
        },
        paused: meta_v.value.paused,
        to_wake: batch.to_wake,
        to_steer: batch.to_steer,
        handler_deliveries: batch.handler_deliveries,
    })
}

async fn append_post_feed<H: Host + ?Sized>(
    host: &H,
    meta_v: &mut store::Versioned<RoomMeta>,
    input: &PostInput,
    meta: (&str, u64, Vec<Principal>),
    appended_seq: &mut Option<u64>,
) -> Result<u64, HostError> {
    if let Some(existing) = *appended_seq {
        meta_v.value.feed_seq = meta_v.value.feed_seq.max(existing);
        return Ok(existing);
    }
    let (event_id, next_seq, mentions) = meta;
    let entry = build_feed_entry(event_id, next_seq, input, mentions, host.now_ms());
    let seq = store::append_feed_reconciling(host, &input.room_id, meta_v, &entry).await?;
    *appended_seq = Some(seq);
    Ok(seq)
}

async fn deliver_handler_posts<H: Host + ?Sized>(
    host: &H,
    input: &PostInput,
    event_id: &str,
    deliveries: Vec<HandlerDelivery>,
) {
    for hd in deliveries {
        let payload = json!({
            "room_id": input.room_id,
            "session_id": hd.session_id,
            "event_id": event_id,
            "from": input.from,
            "text": input.req.text,
            "mentions": input.req.mentions,
            "handler_owner": hd.handler_owner,
        });
        let delivered = host
            .call(&hd.service, "deliver_post", payload)
            .await
            .ok()
            .and_then(|val| val.get("delivered").and_then(Value::as_bool))
            .unwrap_or(false);
        if delivered {
            let _ = mark_delivery_read(host, &hd.session_id, hd.seq).await;
        }
    }
}

async fn mark_delivery_read<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    seq: u64,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut rt_v = get_sess(host, session_id).await?;
        let mut changed = false;
        for d in &mut rt_v.value.open_deliveries {
            if d.seq == seq && d.state == DeliveryState::Pending {
                d.state = DeliveryState::Read;
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let ops = vec![put_op(
            NS_SESS,
            sess_key(session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("mark_delivery_read"))
}

fn dispatch_wakes<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    to_wake: Vec<SessionId>,
    to_steer: Vec<SessionId>,
) {
    for target in to_wake {
        let _ = host.spawn_wake(room_id.to_owned(), target);
    }
    for target in to_steer {
        let _ = host.spawn_steer(room_id.to_owned(), target);
    }
}

fn build_feed_entry(
    event_id: &str,
    seq: u64,
    input: &PostInput,
    mentions: Vec<Principal>,
    now_ms: i64,
) -> FeedEntry {
    FeedEntry {
        id: event_id.to_owned(),
        seq,
        from: input.from.clone(),
        surface: input.surface,
        post: PostCreated {
            text: input.req.text.clone(),
            home: Conversation::Feed,
            mentions,
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
        },
        created_at_ms: now_ms,
    }
}

struct PostContext<'a> {
    meta_v: &'a store::Versioned<RoomMeta>,
    room_tree: &'a RoomTree,
    input: &'a PostInput,
    event_id: &'a str,
}

struct PostBatch {
    ops: Vec<nacho_contracts::storage::KvBatchOp>,
    to_wake: Vec<SessionId>,
    to_steer: Vec<SessionId>,
    delivered_to: Vec<SessionId>,
    handler_deliveries: Vec<HandlerDelivery>,
}

async fn build_post_batch<H: Host + ?Sized>(
    host: &H,
    ctx: &PostContext<'_>,
    deliveries: Vec<Delivery>,
) -> Result<PostBatch, HostError> {
    let mut ops = vec![put_op(
        NS_META,
        room_key(&ctx.input.room_id),
        &ctx.meta_v.value,
        Some(ctx.meta_v.version),
    )?];
    let mut sess_cache: BTreeMap<SessionId, store::Versioned<crate::models::SessionRuntime>> =
        BTreeMap::new();
    record_sender_post(host, ctx, &mut sess_cache).await?;
    let mut to_wake = Vec::new();
    let mut to_steer = Vec::new();
    let mut delivered_to = Vec::new();
    let mut handler_deliveries = Vec::new();
    for delivery in deliveries {
        let Some(target_id) = delivery.to.session_id().map(str::to_owned) else {
            continue;
        };
        if !sess_cache.contains_key(&target_id) {
            sess_cache.insert(target_id.clone(), get_sess(host, &target_id).await?);
        }
        let sess = ctx.room_tree.sessions.get(&target_id);
        if let Some(rt) = sess_cache.get_mut(&target_id) {
            route_delivery_target(
                sess,
                &target_id,
                &delivery,
                &rt.value,
                (&mut to_wake, &mut to_steer, &mut handler_deliveries),
            );
            rt.value.open_deliveries.push(delivery);
            delivered_to.push(target_id);
        }
    }
    for (sid, rt) in sess_cache {
        ops.push(put_op(NS_SESS, sess_key(&sid), &rt.value, Some(rt.version))?);
    }
    Ok(PostBatch {
        ops,
        to_wake,
        to_steer,
        delivered_to,
        handler_deliveries,
    })
}

async fn record_sender_post<H: Host + ?Sized>(
    host: &H,
    ctx: &PostContext<'_>,
    sess_cache: &mut BTreeMap<SessionId, store::Versioned<crate::models::SessionRuntime>>,
) -> Result<(), HostError> {
    let Some(sender_id) = ctx.input.from.session_id() else {
        return Ok(());
    };
    let mut sender_rt = get_sess(host, sender_id).await?;
    if let Some(turn) = sender_rt.value.active_turn.as_mut() {
        turn.post_ids.push(ctx.event_id.to_owned());
        if ctx.input.req.end_turn {
            turn.ended_posts.push(ctx.event_id.to_owned());
        }
        sess_cache.insert(sender_id.to_owned(), sender_rt);
    }
    Ok(())
}

type PostRouteAcc<'a> = (
    &'a mut Vec<SessionId>,
    &'a mut Vec<SessionId>,
    &'a mut Vec<HandlerDelivery>,
);

fn route_delivery_target(
    sess: Option<&SessionRecord>,
    target_id: &str,
    delivery: &Delivery,
    rt: &crate::models::SessionRuntime,
    acc: PostRouteAcc<'_>,
) {
    let (to_wake, to_steer, handler_deliveries) = acc;
    if let Some(rec) = sess
        && let Some(svc) = rec.handler_service.as_deref().filter(|s| !s.is_empty())
    {
        handler_deliveries.push(HandlerDelivery {
            session_id: target_id.to_owned(),
            service: svc.to_owned(),
            handler_owner: rec.handler_owner.clone(),
            seq: delivery.seq,
        });
        return;
    }
    if !delivery.wake || rt.paused {
        return;
    }
    if rt.active_turn.is_none() && !to_wake.iter().any(|id| id == target_id) {
        to_wake.push(target_id.to_owned());
    } else if rt.active_turn.is_some() && !to_steer.iter().any(|id| id == target_id) {
        to_steer.push(target_id.to_owned());
    }
}

pub(crate) async fn set_paused<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: SetPausedReq,
) -> Result<RoomMeta, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut meta_v = load_meta(host, &req.room_id).await?;
        meta_v.value.paused = req.paused;
        let ops = vec![put_op(
            NS_META,
            room_key(&req.room_id),
            &meta_v.value,
            Some(meta_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                ui::emit_ui_updated(host, "room_paused").await;
                return Ok(meta_v.value);
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("set_paused"))
}

pub(crate) async fn steer_session<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: SteerSessionReq,
) -> Result<SteerSessionRes, HostError> {
    if req.text.trim().is_empty() {
        return Err(HostError::new("invalid_argument", "steer text cannot be empty"));
    }
    let steer_id = generate_id("steer")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let tree_v = load_tree(host, &req.room_id).await?;
        let target_id = resolve_session_id(&tree_v.value, &req.session_id)
            .ok_or_else(|| HostError::new("not_found", "session not found"))?;
        let sess = tree_v
            .value
            .sessions
            .get(&target_id)
            .ok_or_else(|| HostError::new("not_found", "session not found"))?;
        if sess.state == SessionState::Closed {
            return Err(HostError::new("session_closed", "cannot steer closed session"));
        }
        let mut rt_v = get_sess(host, &target_id).await?;
        rt_v.value.queued_steers.push(SteerItem {
            prompt: req.text.clone(),
            images: Vec::new(),
            id: Some(steer_id.clone()),
        });
        let should_steer = rt_v.value.active_turn.is_some() && !sess.has_handler();
        let ops = vec![put_op(
            NS_SESS,
            sess_key(&target_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                if should_steer {
                    let _ = host.spawn_steer(req.room_id, target_id.clone());
                }
                return Ok(SteerSessionRes {
                    session_id: target_id,
                    queued: true,
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("steer_session"))
}

pub(crate) async fn set_session_paused<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: SetSessionPausedReq,
) -> Result<SetSessionPausedRes, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let meta_v = load_meta(host, &req.room_id).await?;
        let tree_v = load_tree(host, &req.room_id).await?;
        let target_id = resolve_session_id(&tree_v.value, &req.session_id)
            .ok_or_else(|| HostError::new("not_found", "session not found"))?;
        let sess = tree_v
            .value
            .sessions
            .get(&target_id)
            .ok_or_else(|| HostError::new("not_found", "session not found"))?;
        if sess.state == SessionState::Closed {
            return Err(HostError::new("session_closed", "cannot pause closed session"));
        }
        let mut rt_v = get_sess(host, &target_id).await?;
        rt_v.value.paused = req.paused;
        let should_resume = !req.paused
            && !meta_v.value.paused
            && !sess.has_handler()
            && should_resume_on_unpause(&rt_v.value);
        let ops = vec![put_op(
            NS_SESS,
            sess_key(&target_id),
            &rt_v.value,
            Some(rt_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                if should_resume {
                    let _ = host.spawn_wake(req.room_id, target_id.clone());
                }
                return Ok(SetSessionPausedRes {
                    session_id: target_id,
                    paused: req.paused,
                    resumed: should_resume,
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("set_session_paused"))
}

fn should_resume_on_unpause(rt: &crate::models::SessionRuntime) -> bool {
    if let Some(active) = &rt.active_turn {
        return active.parked;
    }
    rt.open_deliveries
        .iter()
        .any(|d| d.state == DeliveryState::Pending && d.wake)
}

pub(crate) async fn mint_bridge_token<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: MintTokenReq,
) -> Result<LinkMintRes, HostError> {
    let tree_v = load_tree(host, &req.room_id).await?;
    let Some(sess) = tree_v.value.sessions.get(&req.session_id) else {
        return Err(HostError::new("not_found", "session not found in room"));
    };
    if sess.state == SessionState::Closed {
        return Err(HostError::new(
            "session_closed",
            "cannot mint token for closed session",
        ));
    }
    link::mint_token(host, &req.room_id, &req.session_id).await
}

pub(crate) async fn revoke_bridge_token<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    req: RevokeTokenReq,
) -> Result<LinkRevokeRes, HostError> {
    link::revoke_session(host, &req.session_id).await
}

pub(crate) async fn get_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomMeta, HostError> {
    Ok(load_meta(host, room_id).await?.value)
}

pub(crate) async fn list_rooms<H: Host + ?Sized>(host: &H) -> Result<ListRoomsRes, HostError> {
    let ids = get_room_ids(host).await?.value;
    let mut rooms = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(meta) = get_meta(host, &id).await? {
            rooms.push(RoomSummary {
                id: meta.value.id,
                name: meta.value.name,
                paused: meta.value.paused,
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
    let mentions = match req.target_session_id {
        Some(target) if !target.is_empty() => {
            let tree_v = load_tree(host, &req.room_id).await?;
            let mention = tree_v
                .value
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
        },
    };
    post_message(state, host, input).await
}

pub(crate) async fn list_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<ListSessionsRes, HostError> {
    let tree_v = load_tree(host, room_id).await?;
    let tree = tree_v.value.tree();
    let mut sessions = Vec::with_capacity(tree_v.value.sessions.len());
    for session in tree_v.value.sessions.values() {
        let busy = get_sess(host, &session.id).await?.value.active_turn.is_some();
        sessions.push(SessionSummary {
            depth: tree.depth(&session.id),
            busy,
            session: session.clone(),
        });
    }
    Ok(ListSessionsRes {
        room_id: room_id.to_owned(),
        sessions,
    })
}

pub(crate) async fn read_feed<H: Host + ?Sized>(
    host: &H,
    req: ReadFeedReq,
) -> Result<Vec<FeedEntry>, HostError> {
    store::read_feed(host, &req.room_id, req.after_seq, req.limit).await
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

fn resolve_session_id(room_tree: &RoomTree, id_or_name: &str) -> Option<SessionId> {
    if room_tree.sessions.contains_key(id_or_name) {
        return Some(id_or_name.to_owned());
    }
    room_tree
        .sessions
        .values()
        .find(|s| s.state != SessionState::Closed && s.name == id_or_name)
        .map(|s| s.id.clone())
}

fn ensure_unique_name(room_tree: &RoomTree, name: &str) -> Result<(), HostError> {
    if name.is_empty() {
        return Err(HostError::new("invalid_name", "session name cannot be empty"));
    }
    if room_tree
        .sessions
        .values()
        .any(|s| s.state != SessionState::Closed && s.name == name)
    {
        return Err(HostError::new(
            "duplicate_name",
            format!("session '{name}' already exists in room"),
        ));
    }
    Ok(())
}

async fn load_meta<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<store::Versioned<RoomMeta>, HostError> {
    get_meta(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("room '{room_id}' not found")))
}

async fn load_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<store::Versioned<RoomTree>, HostError> {
    get_tree(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("room '{room_id}' not found")))
}
