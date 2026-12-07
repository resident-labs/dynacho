use std::collections::{BTreeMap, BTreeSet};

use dyna_room::types::Principal;
use serde::{Deserialize, Serialize};

use crate::domain::{RoomTreeSnapshot, is_one_shot_tool_grant, resolve_action_actor};
use crate::host::{Gate, Host, HostError};
use crate::integrations::load_room_tree;
use crate::models::{ChainEntry, GrantEntry, OpClass, OpState, Operation, QuestionRecord};
use crate::store::{
    get_authority, get_op_bucket, list_authority, put_authority, put_op_bucket,
};

pub(crate) trait Request {
    fn room_id(&self) -> &str;
    fn requester(&self) -> Option<&str>;
    fn chain(&self) -> &[ChainEntry];
    fn class(&self) -> OpClass;
    fn kind(&self) -> Option<&str>;
}

impl Request for Operation {
    fn room_id(&self) -> &str {
        &self.room_id
    }

    fn requester(&self) -> Option<&str> {
        self.actor.session_id()
    }

    fn chain(&self) -> &[ChainEntry] {
        &self.chain
    }

    fn class(&self) -> OpClass {
        self.class
    }

    fn kind(&self) -> Option<&str> {
        Some(&self.kind)
    }
}

impl Request for QuestionRecord {
    fn room_id(&self) -> &str {
        &self.room_id
    }

    fn requester(&self) -> Option<&str> {
        Some(&self.session_id)
    }

    fn chain(&self) -> &[ChainEntry] {
        &self.chain
    }

    fn class(&self) -> OpClass {
        OpClass::Delegated
    }

    fn kind(&self) -> Option<&str> {
        None
    }
}

pub(crate) fn valid_pattern(pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let segments: Vec<&str> = pattern.split('.').collect();
    let last = segments.len() - 1;
    segments.iter().enumerate().all(|(index, segment)| {
        !segment.is_empty() && (!segment.contains('*') || (*segment == "*" && index == last))
    })
}

pub(crate) fn covers(pattern: &str, kind: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match pattern.strip_suffix(".*") {
        Some(prefix) => kind.starts_with(&format!("{prefix}.")),
        None => pattern == kind,
    }
}

pub(crate) struct RoomView {
    pub snap: Option<RoomTreeSnapshot>,
    pub grants: BTreeMap<String, Vec<GrantEntry>>,
}

pub(crate) async fn load_room_view<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomView, HostError> {
    let snap = load_room_tree(host, room_id).await?;
    let grants = list_authority(host, room_id)
        .await?
        .into_iter()
        .map(|(session, record)| (session, record.entries))
        .collect();
    Ok(RoomView { snap, grants })
}

impl RoomView {
    pub(crate) fn is_root(&self, session: &str) -> bool {
        self.snap.as_ref().is_some_and(|snap| snap.is_root(session))
    }

    pub(crate) fn holds(&self, session: &str, kind: &str) -> bool {
        let Some(snap) = &self.snap else {
            return false;
        };
        if !snap.tree.contains(session) {
            return false;
        }
        if snap.is_root(session) {
            return true;
        }
        self.grants.get(session).is_some_and(|entries| {
            entries.iter().any(|entry| {
                covers(&entry.pattern, kind) && self.granter_counts(&entry.granter, session, kind)
            })
        })
    }

    fn granter_counts(&self, granter: &Principal, grantee: &str, kind: &str) -> bool {
        let Some(snap) = &self.snap else {
            return false;
        };
        match granter {
            Principal::Owner => true,
            Principal::Session { session } => {
                snap.is_root(session)
                    || (snap.tree.above(session, grantee) && self.holds(session, kind))
            }
            _ => false,
        }
    }

    pub(crate) fn patterns(&self, session: &str) -> Vec<String> {
        if self.is_root(session) {
            return vec!["*".to_owned()];
        }
        self.grants
            .get(session)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| self.granter_counts(&entry.granter, session, &entry.pattern))
                    .map(|entry| entry.pattern.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn requester_runs(
        &self,
        op_class: OpClass,
        requester: &Principal,
        kind: &str,
    ) -> bool {
        op_class == OpClass::Delegated
            && requester
                .session_id()
                .is_some_and(|session| self.holds(session, kind))
    }

    pub(crate) fn derive_decider(&self, req: &impl Request) -> Principal {
        self.walk_up(req, &BTreeSet::new())
    }

    pub(crate) fn derive_decider_before_close(
        &self,
        req: &impl Request,
        closed: &BTreeSet<String>,
    ) -> Principal {
        self.walk_up(req, closed)
    }

    fn walk_up(&self, req: &impl Request, reopened: &BTreeSet<String>) -> Principal {
        if req.room_id().is_empty() || req.class() != OpClass::Delegated {
            return Principal::Owner;
        }
        let (Some(snap), Some(requester)) = (&self.snap, req.requester()) else {
            return Principal::Owner;
        };
        let mut current = req
            .chain()
            .iter()
            .filter(|entry| snap.tree.above(&entry.session, requester))
            .min_by_key(|entry| snap.tree.depth(&entry.session))
            .map_or(requester, |entry| entry.session.as_str());
        while let Some(parent) = snap.tree.parent(current) {
            let present =
                snap.is_open(parent) || (snap.tree.contains(parent) && reopened.contains(parent));
            if present && req.kind().is_none_or(|kind| self.holds(parent, kind)) {
                return Principal::session(parent);
            }
            current = parent;
        }
        Principal::Owner
    }

    pub(crate) fn can_decide(&self, req: &impl Request, actor: &Principal) -> bool {
        match actor {
            Principal::Owner => true,
            Principal::Session { session } => {
                if req.room_id().is_empty() || req.requester() == Some(session.as_str()) {
                    return false;
                }
                if self.derive_decider(req) == *actor {
                    return true;
                }
                req.class() == OpClass::Delegated
                    && self
                        .snap
                        .as_ref()
                        .is_some_and(|snap| snap.is_root(session) && snap.is_open(session))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct GrantReq {
    pub room_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    pub session: String,
    pub kinds: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct GrantRes {
    pub session: String,
    pub kinds: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RevokeRes {
    pub session: String,
    pub removed: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AuthorityReq {
    pub room_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct AuthorityRes {
    pub session: String,
    pub root: bool,
    pub patterns: Vec<String>,
}

fn require_room_view(view: &RoomView) -> Result<&RoomTreeSnapshot, HostError> {
    view.snap
        .as_ref()
        .ok_or_else(|| HostError::new("not_found", "the room's session tree is not available"))
}

fn check_kinds(req: &GrantReq) -> Result<(), HostError> {
    if req.room_id.trim().is_empty() || req.session.trim().is_empty() || req.kinds.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "room_id, session and kinds are required",
        ));
    }
    match req.kinds.iter().find(|kind| !valid_pattern(kind)) {
        Some(bad) => Err(HostError::new(
            "invalid_input",
            format!(
                "'{bad}' is not a kind pattern; use dot-separated segments, with * only as the last one"
            ),
        )),
        None => Ok(()),
    }
}

fn check_may_grant(view: &RoomView, actor: &Principal, req: &GrantReq) -> Result<(), HostError> {
    let snap = require_room_view(view)?;
    if !snap.tree.contains(&req.session) || snap.is_root(&req.session) {
        return Err(HostError::new(
            "invalid_input",
            "grants go to a session of the room other than its root",
        ));
    }
    let Principal::Session { session: granter } = actor else {
        return Ok(());
    };
    if !snap.is_open(granter) || !snap.tree.above(granter, &req.session) {
        return Err(HostError::new(
            "forbidden",
            "a session grants only inside its own subtree",
        ));
    }
    match req.kinds.iter().find(|kind| !view.holds(granter, kind)) {
        Some(kind) => Err(HostError::new(
            "forbidden",
            format!("you cannot grant more than you hold: {kind}"),
        )),
        None => Ok(()),
    }
}

pub(crate) async fn grant_locked<H: Host + ?Sized>(
    host: &H,
    view: &RoomView,
    actor: &Principal,
    req: &GrantReq,
) -> Result<(), HostError> {
    check_kinds(req)?;
    check_may_grant(view, actor, req)?;
    let mut record = get_authority(host, &req.room_id, &req.session).await?;
    for kind in &req.kinds {
        let entry = GrantEntry {
            pattern: kind.clone(),
            granter: actor.clone(),
        };
        if !record.entries.contains(&entry) {
            record.entries.push(entry);
        }
    }
    put_authority(host, &req.room_id, &req.session, &record).await
}

pub(crate) async fn handle_grant<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: GrantReq,
) -> Result<GrantRes, HostError> {
    check_kinds(&req)?;
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let view = load_room_view(host, &req.room_id).await?;
    let _hold = gate.hold().await;
    grant_locked(host, &view, &actor, &req).await?;
    Ok(GrantRes {
        session: req.session,
        kinds: req.kinds,
    })
}

fn may_revoke(view: &RoomView, actor: &Principal, entry: &GrantEntry) -> bool {
    let Principal::Session { session } = actor else {
        return matches!(actor, Principal::Owner);
    };
    let Some(snap) = &view.snap else {
        return false;
    };
    if snap.is_root(session) || entry.granter == *actor {
        return true;
    }
    match &entry.granter {
        Principal::Session { session: granter } => {
            snap.tree.above(session, granter) && view.holds(session, &entry.pattern)
        }
        _ => false,
    }
}

pub(crate) async fn handle_revoke<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: GrantReq,
) -> Result<RevokeRes, HostError> {
    check_kinds(&req)?;
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let view = load_room_view(host, &req.room_id).await?;
    require_room_view(&view)?;
    let _hold = gate.hold().await;
    let mut record = get_authority(host, &req.room_id, &req.session).await?;
    let matching = record
        .entries
        .iter()
        .filter(|entry| req.kinds.contains(&entry.pattern))
        .count();
    if matching == 0 {
        return Err(HostError::new("not_found", "no such grant"));
    }
    let mut removed_patterns = Vec::new();
    record.entries.retain(|entry| {
        if req.kinds.contains(&entry.pattern) && may_revoke(&view, &actor, entry) {
            removed_patterns.push(entry.pattern.clone());
            false
        } else {
            true
        }
    });
    let removed = removed_patterns.len();
    if removed == 0 {
        return Err(HostError::new(
            "forbidden",
            "only the granter, a session above it with that authority, the room's root or the owner revokes a grant",
        ));
    }
    put_authority(host, &req.room_id, &req.session, &record).await?;
    withdraw_covered_one_shots(host, &req.room_id, &req.session, &removed_patterns).await?;
    Ok(RevokeRes {
        session: req.session,
        removed,
    })
}

async fn withdraw_covered_one_shots<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session: &str,
    removed_patterns: &[String],
) -> Result<(), HostError> {
    let mut bucket = get_op_bucket(host, room_id).await?;
    let now = host.now_ms();
    let mut changed = false;
    for op in &mut bucket.ops {
        if op.state == OpState::Approved
            && is_one_shot_tool_grant(op)
            && op.actor.session_id() == Some(session)
            && removed_patterns.iter().any(|pattern| covers(pattern, &op.kind))
        {
            op.state = OpState::Withdrawn;
            op.updated_at_ms = now;
            changed = true;
        }
    }
    if changed {
        put_op_bucket(host, room_id, &bucket).await?;
    }
    Ok(())
}

pub(crate) async fn handle_authority<H: Host + ?Sized>(
    host: &H,
    req: AuthorityReq,
) -> Result<AuthorityRes, HostError> {
    let actor = resolve_action_actor(req.actor_session.as_deref());
    let session = match (&req.session, &actor) {
        (Some(named), _) => named.clone(),
        (None, Principal::Session { session }) => session.clone(),
        (None, _) => {
            return Err(HostError::new("invalid_input", "name a session"));
        }
    };
    let view = load_room_view(host, &req.room_id).await?;
    require_room_view(&view)?;
    Ok(AuthorityRes {
        root: view.is_root(&session),
        patterns: view.patterns(&session),
        session,
    })
}
