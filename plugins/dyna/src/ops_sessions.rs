use std::collections::{HashMap, HashSet};

use dyna_room::api::{CloseSessionReq, CloseSessionRes, StartSessionReq, StartSessionRes};
use dyna_room::render::render_session_started;
use dyna_room::route::{DroppedNotice, Endpoint, drop_undelivered};
use dyna_room::tree::Tree;
use dyna_room::types::{
    BoxState, BoxWant, Conversation, PostCreated, Principal, ReplyChannel,
    ReplyKind, SessionId, SessionState, Surface,
};
use nacho_contracts::services;
use nacho_contracts::tools::CancelTurnReq;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::{Session, load_session, standing};
use crate::host::{Host, HostError, call_void};
use crate::manifest::TOPIC_SESSION_CLOSED;
use crate::models::{
    EntryDelivery, FeedEntry, PostNoticeReq, RoomMeta, RoomTree, SessionRecord, SessionRuntime,
    SetSessionPausedReq, SetSessionPausedRes, SteerItem, SteerSessionReq, SteerSessionRes,
};
use crate::ops::{load_meta, load_tree, post_notice, resolve_session_id};
use crate::push_store::{NS_PUSH_LAST_BRANCH, NS_PUSH_OWNED_BRANCH, room_branch_key};
use crate::redraw;
use crate::resp;
use crate::runtime_route;
use crate::session_meta;
use crate::store::{
    self, NS_INDEX, NS_SESS, generate_id, put_kv, put_tree, room_key, sess_key, sess_room_key,
};
use crate::workspace::clear_bound_sandbox;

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

fn handoff_repo<'a>(meta: &'a RoomMeta, requested: Option<&str>) -> Result<&'a str, HostError> {
    let repo = match (requested, meta.repos.as_slice()) {
        (Some(repo), repos) => repos.iter().find(|r| r.repo.eq_ignore_ascii_case(repo)),
        (None, [repo]) => Some(repo),
        (None, []) => None,
        (None, _) => {
            return Err(HostError::new(
                "repo_required",
                "specify repo for a branch handoff in a multi-repository room",
            ));
        }
    };
    repo.map(|r| r.repo.as_str()).ok_or_else(|| {
        HostError::new(
            "repo_not_authorized",
            "branch handoff requires a repository registered in this room",
        )
    })
}

async fn validate_handoff<'a, H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &'a StartSessionReq,
    meta: &'a RoomMeta,
) -> Result<Option<(&'a str, &'a str)>, HostError> {
    let Some(branch) = req.branch.as_deref() else {
        return if req.repo.is_some() {
            Err(HostError::new(
                "invalid_args",
                "session.start repo requires branch",
            ))
        } else {
            Ok(None)
        };
    };
    crate::push_store::validate_branch(branch)?;
    let repo = handoff_repo(meta, req.repo.as_deref())?;
    let starter = match caller {
        Principal::Owner => &meta.root_session_id,
        Principal::Session { session } => {
            crate::api::verify_open_session(host, &meta.id, session).await?;
            session
        }
        _ => {
            return Err(HostError::new(
                "forbidden",
                "branch handoff requires a session or owner",
            ));
        }
    };
    if !crate::push_store::caller_may_push_branch(host, (&meta.id, starter), None, (repo, branch))
        .await?
    {
        return Err(HostError::new(
            "branch_not_allowed",
            format!("starter cannot hand off {repo}:{branch}"),
        ));
    }
    let (owner, name) = dyna_room::repo::split_repo(repo)
        .ok_or_else(|| HostError::new("invalid_repo", format!("invalid repository '{repo}'")))?;
    crate::hydrate::read_required_branch(host, owner, name, branch).await?;
    Ok(Some((repo, branch)))
}

pub(crate) async fn validate_start_session<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &StartSessionReq,
    meta: &RoomMeta,
) -> Result<(SessionId, Option<String>), HostError> {
    crate::profile::check_start_profile(host, req).await?;
    let _ = resolve_handler_owner(req.handler_service.as_deref(), req.handler_owner.as_deref())?;
    let tree = load_tree(host, &req.room_id).await?;
    let parent_id = resolve_parent(&tree, caller, req.parent.as_deref())?;
    ensure_unique_name(&tree, &req.name)?;
    let handoff = validate_handoff(host, caller, req, meta).await?;
    Ok((parent_id, handoff.map(|(repo, _)| repo.to_owned())))
}

pub(crate) async fn start_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: StartSessionReq,
) -> Result<StartSessionRes, HostError> {
    crate::profile::check_start_profile(host, &req).await?;
    let handler =
        resolve_handler_owner(req.handler_service.as_deref(), req.handler_owner.as_deref())?;
    let session_id = generate_id("ses")?;
    let brief_event_id = generate_id("evt")?;
    let start_ids = (session_id.as_str(), brief_event_id.as_str(), &handler);
    let (res, should_wake) = commit_start(state, host, &caller, &req, start_ids).await?;
    if req.branch.is_none()
        && let Some(parent_id) = res.session.parent.as_deref()
    {
        resp::hold_child(host, parent_id, &res.session.id, &res.session.name).await?;
    }
    if should_wake {
        host.spawn_wake(req.room_id, res.session.id.clone());
    }
    redraw::emit_ui_updated(host, "session_started").await;
    Ok(res)
}

fn resolve_handler_owner(
    handler_service: Option<&str>,
    handler_owner: Option<&str>,
) -> Result<(Option<String>, Option<String>), HostError> {
    let svc = handler_service
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(svc) = svc else {
        return Ok((None, None));
    };
    let owner = handler_owner
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            HostError::new(
                "forbidden",
                "handler_service requires handler_owner",
            )
        })?;
    Ok((Some(svc), Some(owner)))
}

type StartIds<'a> = (&'a str, &'a str, &'a (Option<String>, Option<String>));

async fn commit_start<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: &Principal,
    req: &StartSessionReq,
    ids: StartIds<'_>,
) -> Result<(StartSessionRes, bool), HostError> {
    let (session_id, brief_event_id, handler) = ids;
    let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
    let meta = load_meta(host, &req.room_id).await?;
    let mut tree = load_tree(host, &req.room_id).await?;
    let parent_id = resolve_parent(&tree, caller, req.parent.as_deref())?;
    ensure_unique_name(&tree, &req.name)?;
    let handoff = validate_handoff(host, caller, req, &meta).await?;
    let record = build_session_record(session_id, parent_id.clone(), req, handler, host.now_ms());
    tree.sessions.insert(session_id.to_owned(), record.clone());
    let depth = tree.tree().depth(session_id);
    let start = ChildStart {
        child: &record,
        parent_id: &parent_id,
        meta: &meta,
        tree: &mut tree,
        brief: StartBrief {
            event_id: brief_event_id,
            session_id,
            caller,
            text: render_session_started(&req.goal, &req.done_when, &req.brief),
        },
    };
    let wake = if let Some(target) = handoff {
        start.handoff(host, target).await?
    } else {
        start.ordinary(host).await?
    };
    Ok((
        StartSessionRes {
            session: record,
            depth,
        },
        wake,
    ))
}

struct ChildStart<'a> {
    child: &'a SessionRecord,
    parent_id: &'a str,
    meta: &'a RoomMeta,
    tree: &'a mut RoomTree,
    brief: StartBrief<'a>,
}

impl ChildStart<'_> {
    fn has_brief(&self) -> bool {
        !self.brief.text.is_empty() && !self.child.has_handler()
    }

    async fn bind_runtime<H: Host + ?Sized>(&self, host: &H) -> Result<(), HostError> {
        runtime_route::bind_session_runtime(
            host,
            &self.child.id,
            self.child.runtime.as_deref(),
            self.meta.runtime.as_deref(),
        )
        .await
    }

    async fn save_child<H: Host + ?Sized>(
        &self,
        host: &H,
        watermark: u64,
    ) -> Result<(), HostError> {
        let id = &self.child.id;
        session_meta::create_child(host, id, &self.child.name, self.parent_id).await?;
        let runtime = SessionRuntime {
            last_activity_ms: self.child.created_at_ms,
            box_changed_ms: self.child.created_at_ms,
            watermark,
            ..Default::default()
        };
        put_kv(host, NS_SESS, &sess_key(id), &runtime).await?;
        put_kv(host, NS_INDEX, &sess_room_key(id), &self.meta.id).await
    }

    async fn ordinary<H: Host + ?Sized>(&self, host: &H) -> Result<bool, HostError> {
        self.bind_runtime(host).await?;
        let watermark = if self.has_brief() {
            enqueue_start_brief(host, &self.meta.id, &self.brief)
                .await?
                .saturating_sub(1)
        } else {
            0
        };
        self.save_child(host, watermark).await?;
        put_tree(host, &self.meta.id, self.tree).await?;
        Ok(self.has_brief() && !self.meta.paused)
    }

    async fn handoff<H: Host + ?Sized>(
        mut self,
        host: &H,
        target: (&str, &str),
    ) -> Result<bool, HostError> {
        let (repo, branch) = target;
        let previous =
            crate::push_store::transfer_branch(host, &self.meta.id, &self.child.id, repo, branch)
                .await?;
        let mut published = false;
        if let Err(error) = self.publish_handoff(host, target, &mut published).await {
            self.rollback_handoff(host, target, previous, published)
                .await?;
            return Err(error);
        }
        Ok(self.has_brief() && !self.meta.paused)
    }

    async fn publish_handoff<H: Host + ?Sized>(
        &self,
        host: &H,
        (repo, branch): (&str, &str),
        published: &mut bool,
    ) -> Result<(), HostError> {
        let id = &self.child.id;
        let watermark = store::feed_head(host, &self.meta.id)
            .await?
            .unwrap_or_default();
        self.save_child(host, watermark).await?;
        crate::push_store::set_handoff_tip(host, id, repo, branch).await?;
        resp::hold_child(host, self.parent_id, id, &self.child.name).await?;
        self.bind_runtime(host).await?;
        put_tree(host, &self.meta.id, self.tree).await?;
        *published = true;
        if self.has_brief() {
            enqueue_start_brief(host, &self.meta.id, &self.brief).await?;
        }
        Ok(())
    }

    async fn rollback_handoff<H: Host + ?Sized>(
        &mut self,
        host: &H,
        (repo, branch): (&str, &str),
        previous: Value,
        published: bool,
    ) -> Result<(), HostError> {
        let id = &self.child.id;
        let room_id = &self.meta.id;
        self.tree.sessions.remove(id);
        let owner_key = room_branch_key(room_id, repo, branch);
        let hint_key = crate::hydrate::push_binding_key(id, repo);
        let cleanup = [
            put_kv(host, NS_PUSH_OWNED_BRANCH, &owner_key, &previous).await,
            if published {
                put_tree(host, room_id, self.tree).await
            } else {
                Ok(())
            },
            resp::release_child(host, self.parent_id, id).await,
            store::del_kv(host, NS_PUSH_LAST_BRANCH, &hint_key).await,
            store::del_kv(host, NS_INDEX, &sess_room_key(id)).await,
            store::del_kv(host, NS_SESS, &sess_key(id)).await,
            call_void(
                host,
                services::SESSION,
                "delete_session",
                &json!({ "id": id }),
            )
            .await,
        ];
        cleanup.into_iter().collect()
    }
}

fn resolve_parent(
    room_tree: &RoomTree,
    caller: &Principal,
    requested: Option<&str>,
) -> Result<SessionId, HostError> {
    let resolved =
        requested.map(|p| resolve_session_id(room_tree, p).unwrap_or_else(|| p.to_owned()));
    let parent = room_tree
        .tree()
        .parent_for(caller, resolved.as_deref())
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    if room_tree
        .sessions
        .get(&parent)
        .is_some_and(|sess| sess.state == SessionState::Closed)
    {
        return Err(HostError::new(
            "parent_closed",
            "cannot start a session under a closed parent",
        ));
    }
    Ok(parent)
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
        runtime: runtime_route::normalize_runtime(req.runtime.as_deref()),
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
    room_id: &str,
    brief: &StartBrief<'_>,
) -> Result<u64, HostError> {
    let reply = ReplyChannel {
        kind: ReplyKind::Final,
        target: Some(brief.caller.clone()),
        home: Conversation::Feed,
        reply_to: String::new(),
    };
    let entry = FeedEntry {
        id: brief.event_id.to_owned(),
        seq: 0,
        from: brief.caller.clone(),
        surface: Surface::Session,
        post: PostCreated {
            text: brief.text.clone(),
            home: Conversation::Feed,
            mentions: vec![Principal::session(brief.session_id.to_owned())],
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
            attachments: Vec::new(),
        },
        created_at_ms: host.now_ms(),
        deliveries: vec![EntryDelivery::wake(brief.session_id, Surface::Session, reply)],
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    };
    store::append_post(host, room_id, &entry).await
}

pub(crate) async fn close_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: CloseSessionReq,
) -> Result<CloseSessionRes, HostError> {
    let tree = load_tree(host, &req.room_id).await?;
    let (_, order) = close_plan(&tree, &caller, &req)?;
    hand_up_close_holds(host, &tree, &order).await?;
    let commit = commit_close(state, host, (&caller, &req), &order).await?;
    let CloseCommit {
        res,
        paused,
        notices,
        tree,
        turns,
    } = commit;
    cancel_closed_turns(host, &turns).await;
    let to_wake = notice_targets(&tree, &notices);
    for id in &res.closed {
        state.drop_gate(&sess_key(id));
    }
    let _ = host
        .emit(
            TOPIC_SESSION_CLOSED,
            json!({ "room_id": &req.room_id, "closed": &res.closed }),
        )
        .await;
    if !paused {
        for target in to_wake {
            host.spawn_wake(req.room_id.clone(), target);
        }
    }
    redraw::emit_ui_updated(host, "session_closed").await;
    release_closed_sandboxes(state, host, &req.room_id, &res.closed).await;
    Ok(res)
}

async fn release_closed_sandboxes<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    closed: &[SessionId],
) {
    let mut failed_bindings = crate::hydrate::on_sessions_closed(state, host, closed).await;
    let mut failed = Vec::new();
    for id in closed {
        if clear_bound_sandbox(host, id).await.is_err() {
            failed.push(id.as_str());
        }
    }
    failed_bindings.sort();
    failed_bindings.dedup();
    let notice = match (failed.is_empty(), failed_bindings.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!(
            "Closed these sessions, but could not release their sandboxes: {}",
            failed.join(", ")
        )),
        (true, false) => Some(format!(
            "Closed these sessions, but could not clean up their checkout bindings: {}",
            failed_bindings.join(", ")
        )),
        (false, false) => Some(format!(
            "Closed these sessions, but could not release their sandboxes ({}) or clean up their checkout bindings ({})",
            failed.join(", "),
            failed_bindings.join(", ")
        )),
    };
    if let Some(text) = notice {
        let _ = post_notice(
            state,
            host,
            PostNoticeReq {
                room_id: room_id.to_owned(),
                target_session_id: None,
                text,
                notice_kind: None,
                client_id: None,
                immediate: false,
                attachments: Vec::new(),
            },
        )
        .await;
    }
}

pub(crate) async fn any_active_work<H: Host + ?Sized>(
    host: &H,
    order: &[SessionId],
) -> Result<bool, HostError> {
    let mut has_active_work = false;
    for id in order {
        let holds = resp::list_holds(host, id).await?;
        if standing(host, id).await?.busy || !holds.is_empty() {
            has_active_work = true;
        }
    }
    Ok(has_active_work)
}

struct CloseCommit {
    res: CloseSessionRes,
    paused: bool,
    notices: Vec<DroppedNotice>,
    tree: RoomTree,
    turns: Vec<SessionId>,
}

pub(crate) fn close_plan(
    room_tree: &RoomTree,
    caller: &Principal,
    req: &CloseSessionReq,
) -> Result<(SessionId, Vec<SessionId>), HostError> {
    let target_id = resolve_session_id(room_tree, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let tree = room_tree.tree();
    if !tree.can_manage(caller, &target_id) {
        return Err(HostError::new("forbidden", "caller cannot manage target session"));
    }
    let order = tree
        .close_order(&target_id)
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    Ok((target_id, order))
}

async fn commit_close<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    call: (&Principal, &CloseSessionReq),
    order: &[SessionId],
) -> Result<CloseCommit, HostError> {
    let (caller, req) = call;
    let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
    let meta = load_meta(host, &req.room_id).await?;
    let mut tree = load_tree(host, &req.room_id).await?;
    let (_, current) = close_plan(&tree, caller, req)?;
    if current != order {
        return Err(HostError::new(
            "conflict",
            "the session tree changed while closing, retry",
        ));
    }
    let mut sorted = order.to_vec();
    sorted.sort();
    let mut runtimes = Vec::with_capacity(sorted.len());
    for id in &sorted {
        runtimes.push((id.clone(), load_session(state, host, &req.room_id, id).await?));
    }
    let routing = tree.tree();
    for id in order {
        if let Some(rec) = tree.sessions.get_mut(id) {
            rec.state = SessionState::Closed;
        }
    }
    let endpoints = tree.endpoints();
    let turns = closing_turns(&tree, &runtimes);
    let mut dropped_total = 0usize;
    let mut notices = Vec::new();
    for (id, rt) in &mut runtimes {
        let (dropped, notice) = close_runtime_session(&routing, &endpoints, id, &mut rt.value);
        dropped_total += dropped;
        notices.extend(notice);
    }
    let seed = generate_id("evt")?;
    for (idx, notice) in notices.iter().enumerate() {
        let entry = dropped_notice_entry(&format!("{seed}_{idx}"), notice, host.now_ms());
        store::append_post(host, &req.room_id, &entry).await?;
    }
    persist_closed_sessions(host, &req.room_id, &tree, &runtimes).await?;
    Ok(CloseCommit {
        res: CloseSessionRes {
            closed: order.to_vec(),
            dropped_deliveries: dropped_total,
        },
        paused: meta.paused,
        notices,
        tree,
        turns,
    })
}

fn closing_turns(tree: &RoomTree, runtimes: &[(SessionId, Session)]) -> Vec<SessionId> {
    runtimes
        .iter()
        .filter(|(id, rt)| {
            rt.value.active_turn.is_some()
                || tree.sessions.get(id).is_some_and(SessionRecord::has_handler)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

fn close_runtime_session(
    routing: &Tree,
    endpoints: &HashMap<SessionId, Endpoint>,
    id: &SessionId,
    rt: &mut SessionRuntime,
) -> (usize, Option<DroppedNotice>) {
    let dropped = drop_undelivered(
        routing,
        endpoints,
        id,
        &mut rt.open_deliveries,
        &HashSet::new(),
    );
    rt.active_turn = None;
    rt.replies_owed.clear();
    (dropped.dropped_count, dropped.notify)
}

pub(crate) async fn cancel_closed_turns<H: Host + ?Sized>(host: &H, turns: &[SessionId]) {
    for id in turns {
        let req = CancelTurnReq {
            session_id: id.clone(),
        };
        if let Err(err) = call_void(host, services::RUNTIMES, "cancel_turn", &req).await
            && err.code == "service_not_found"
        {
            let _ = call_void(host, services::LOOP, "cancel_turn", &req).await;
        }
    }
}

async fn persist_closed_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    tree: &RoomTree,
    runtimes: &[(SessionId, Session)],
) -> Result<(), HostError> {
    for (id, _) in runtimes {
        crate::quota_wait::clear(host, room_id, id).await?;
    }
    put_tree(host, room_id, tree).await?;
    for (id, rt) in runtimes {
        rt.save(host).await?;
        let _ = resp::discard_job_holds(host, id).await;
    }
    Ok(())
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
        if let Err(err) = resp::transfer_non_jobs(host, id, parent_id).await {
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

fn notice_targets(room_tree: &RoomTree, notices: &[DroppedNotice]) -> Vec<SessionId> {
    let mut to_wake = Vec::new();
    for notice in notices {
        if room_tree
            .sessions
            .get(&notice.to)
            .is_some_and(SessionRecord::has_handler)
        {
            continue;
        }
        if !to_wake.contains(&notice.to) {
            to_wake.push(notice.to.clone());
        }
    }
    to_wake
}

fn dropped_notice_entry(id: &str, notice: &DroppedNotice, now_ms: i64) -> FeedEntry {
    FeedEntry {
        id: id.to_owned(),
        seq: 0,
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
            attachments: Vec::new(),
        },
        created_at_ms: now_ms,
        deliveries: vec![EntryDelivery::batched_wake(
            &notice.to,
            Surface::Engine,
            ReplyChannel::none(),
        )],
        end_turn: false,
        notice_kind: None,
        attachments: Vec::new(),
    }
}

pub(crate) async fn validate_move_session<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    req: &MoveSessionReq,
) -> Result<(SessionId, SessionId), HostError> {
    let room_tree = load_tree(host, &req.room_id).await?;
    let session_id = resolve_session_id(&room_tree, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let parent_id = resolve_session_id(&room_tree, &req.new_parent)
        .ok_or_else(|| HostError::new("not_found", "new parent not found"))?;
    let tree = room_tree.tree();
    if !tree.can_manage(caller, &session_id) {
        return Err(HostError::new("forbidden", "caller cannot manage target session"));
    }
    tree.parent_for(caller, Some(&parent_id))
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    tree.check_move(&session_id, &parent_id)
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    Ok((session_id, parent_id))
}

pub(crate) async fn move_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: MoveSessionReq,
) -> Result<MoveSessionRes, HostError> {
    let (res, old_parent, name) = commit_move(state, host, &caller, &req).await?;
    if old_parent.as_deref() != Some(res.parent.as_str()) {
        if let Some(old) = old_parent.as_deref() {
            resp::release_child(host, old, &res.session_id).await?;
        }
        resp::hold_child(host, &res.parent, &res.session_id, &name).await?;
    }
    redraw::emit_ui_updated(host, "session_moved").await;
    Ok(res)
}

async fn commit_move<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: &Principal,
    req: &MoveSessionReq,
) -> Result<(MoveSessionRes, Option<SessionId>, String), HostError> {
    let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
    let mut room_tree = load_tree(host, &req.room_id).await?;
    let session_id = resolve_session_id(&room_tree, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let parent_id = resolve_session_id(&room_tree, &req.new_parent)
        .ok_or_else(|| HostError::new("not_found", "new parent not found"))?;
    let tree = room_tree.tree();
    if !tree.can_manage(caller, &session_id) {
        return Err(HostError::new("forbidden", "caller cannot manage target session"));
    }
    tree.parent_for(caller, Some(&parent_id))
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    tree.check_move(&session_id, &parent_id)
        .map_err(|err| HostError::new("tree_error", err.to_string()))?;
    let mut old_parent = None;
    let mut name = session_id.clone();
    if let Some(rec) = room_tree.sessions.get_mut(&session_id) {
        old_parent = rec.parent.clone();
        name = rec.name.clone();
        rec.parent = Some(parent_id.clone());
    }
    let depth = room_tree.tree().depth(&session_id);
    session_meta::create_child(host, &session_id, &name, &parent_id).await?;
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

pub(crate) async fn steer_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SteerSessionReq,
) -> Result<SteerSessionRes, HostError> {
    if req.text.trim().is_empty() {
        return Err(HostError::new("invalid_argument", "steer text cannot be empty"));
    }
    let room_tree = load_tree(host, &req.room_id).await?;
    let target_id = resolve_session_id(&room_tree, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let sess = room_tree
        .sessions
        .get(&target_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    if sess.state == SessionState::Closed {
        return Err(HostError::new("session_closed", "cannot steer closed session"));
    }
    let mut runtime = load_session(state, host, &req.room_id, &target_id).await?;
    let waiting = !runtime.value.paused && runtime.value.active_turn.is_none()
        && crate::quota_wait::get(host, &req.room_id, &target_id).await?.is_some();
    runtime.value.queued_steers.push(SteerItem::plain(req.text));
    runtime.save(host).await?;
    drop(runtime);
    if waiting {
        host.spawn_wake(req.room_id, target_id.clone());
    }
    Ok(SteerSessionRes {
        session_id: target_id,
        queued: true,
    })
}

pub(crate) async fn set_session_paused<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetSessionPausedReq,
) -> Result<SetSessionPausedRes, HostError> {
    let meta = load_meta(host, &req.room_id).await?;
    let room_tree = load_tree(host, &req.room_id).await?;
    let target_id = resolve_session_id(&room_tree, &req.session_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let sess = room_tree
        .sessions
        .get(&target_id)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    if sess.state == SessionState::Closed {
        return Err(HostError::new("session_closed", "cannot pause closed session"));
    }
    let mut rt = load_session(state, host, &req.room_id, &target_id).await?;
    rt.value.paused = req.paused;
    let should_resume = !req.paused
        && !meta.paused
        && !sess.has_handler()
        && should_resume_on_unpause(&rt.value);
    rt.save(host).await?;
    drop(rt);
    if should_resume {
        host.spawn_wake(req.room_id, target_id.clone());
    }
    Ok(SetSessionPausedRes {
        session_id: target_id,
        paused: req.paused,
        resumed: should_resume,
    })
}

fn should_resume_on_unpause(rt: &SessionRuntime) -> bool {
    if let Some(active) = &rt.active_turn {
        return active.parked;
    }
    crate::waiting::has_pending_wake(rt)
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
