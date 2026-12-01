use std::collections::{BTreeMap, HashMap};

use dyna_room::api::{RoomTree, SessionBehavior, SessionRecord};
use dyna_room::types::{BoxState, BoxWant, PendingReason, RoomId, SessionId, SessionState};
use nacho_contracts::services;
use nacho_contracts::session::{
    CreateChildSessionReq, CreateSessionReq, GetSessionReq, ListSessionsRes, SessionMeta,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::models::RoomMeta;
use crate::store::{
    NS_META, NS_TREE, get_meta, get_room_ids, get_stored_tree, put_kv, room_key,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSessionRecord {
    pub id: SessionId,
    pub room_id: RoomId,
    pub name: String,
    #[serde(default, rename = "parent", skip_serializing)]
    pub legacy_parent: Option<Value>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub state: SessionState,
    #[serde(default)]
    pub box_state: BoxState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason: Option<PendingReason>,
    #[serde(default)]
    pub box_want: BoxWant,
    #[serde(flatten)]
    pub behavior: SessionBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_budget: Option<u32>,
    #[serde(default)]
    pub created_at_ms: i64,
}

impl From<&SessionRecord> for StoredSessionRecord {
    fn from(rec: &SessionRecord) -> Self {
        Self {
            id: rec.id.clone(),
            room_id: rec.room_id.clone(),
            name: rec.name.clone(),
            legacy_parent: None,
            host: rec.host.clone(),
            profile: rec.profile.clone(),
            state: rec.state,
            box_state: rec.box_state,
            pending_reason: rec.pending_reason,
            box_want: rec.box_want,
            behavior: rec.behavior.clone(),
            handler_service: rec.handler_service.clone(),
            handler_owner: rec.handler_owner.clone(),
            step_budget: rec.step_budget,
            created_at_ms: rec.created_at_ms,
        }
    }
}

impl StoredSessionRecord {
    pub(crate) fn into_record(self, parent: Option<SessionId>) -> SessionRecord {
        SessionRecord {
            id: self.id,
            room_id: self.room_id,
            name: self.name,
            parent,
            host: self.host,
            profile: self.profile,
            state: self.state,
            box_state: self.box_state,
            pending_reason: self.pending_reason,
            box_want: self.box_want,
            behavior: self.behavior,
            handler_service: self.handler_service,
            handler_owner: self.handler_owner,
            step_budget: self.step_budget,
            created_at_ms: self.created_at_ms,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct StoredRoomTree {
    #[serde(default)]
    pub sessions: BTreeMap<SessionId, StoredSessionRecord>,
}

impl From<&RoomTree> for StoredRoomTree {
    fn from(tree: &RoomTree) -> Self {
        let sessions = tree
            .sessions
            .iter()
            .map(|(id, rec)| (id.clone(), StoredSessionRecord::from(rec)))
            .collect();
        Self { sessions }
    }
}

impl StoredRoomTree {
    pub(crate) fn into_room_tree(self, parents: &HashMap<SessionId, Option<SessionId>>) -> RoomTree {
        let sessions = self
            .sessions
            .into_iter()
            .map(|(id, rec)| {
                let parent = parents.get(&id).cloned().flatten();
                (id, rec.into_record(parent))
            })
            .collect();
        RoomTree { sessions }
    }
}

pub(crate) fn subagent_parent(meta: &SessionMeta) -> Option<SessionId> {
    meta.parent_session_id
        .as_deref()
        .filter(|p| !p.is_empty() && meta.is_subagent())
        .map(str::to_owned)
}

pub(crate) fn root_title(room_name: &str, root_name: &str) -> String {
    let trimmed = room_name.trim();
    if trimmed.is_empty() {
        root_name.to_owned()
    } else {
        format!("{trimmed} / {root_name}")
    }
}

pub(crate) async fn create_root<H: Host + ?Sized>(
    host: &H,
    id: &str,
    title: &str,
) -> Result<(), HostError> {
    let req = CreateSessionReq {
        id: id.to_owned(),
        title: title.to_owned(),
    };
    let _: SessionMeta = call_json(host, services::SESSION, "create_session", &req).await?;
    Ok(())
}

pub(crate) async fn create_child<H: Host + ?Sized>(
    host: &H,
    id: &str,
    title: &str,
    parent_id: &str,
) -> Result<(), HostError> {
    let req = CreateChildSessionReq {
        id: id.to_owned(),
        title: title.to_owned(),
        parent_session_id: parent_id.to_owned(),
    };
    let _: SessionMeta = call_json(host, services::SESSION, "create_child_session", &req).await?;
    Ok(())
}

pub(crate) async fn get_parent<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<SessionId>, HostError> {
    let req = GetSessionReq {
        id: session_id.to_owned(),
    };
    match call_json::<_, _, SessionMeta>(host, services::SESSION, "get_session", &req).await {
        Ok(meta) => Ok(subagent_parent(&meta)),
        Err(err) if err.code == "not_found" => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) async fn list_parents<H: Host + ?Sized>(
    host: &H,
) -> Result<HashMap<SessionId, Option<SessionId>>, HostError> {
    let res: ListSessionsRes =
        call_json(host, services::SESSION, "list_sessions", &json!({})).await?;
    Ok(res
        .sessions
        .into_iter()
        .map(|meta| {
            let parent = subagent_parent(&meta);
            (meta.id, parent)
        })
        .collect())
}

pub(crate) async fn migrate_parents<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let res: ListSessionsRes =
        call_json(host, services::SESSION, "list_sessions", &json!({})).await?;
    let metas: HashMap<String, SessionMeta> = res
        .sessions
        .into_iter()
        .map(|meta| (meta.id.clone(), meta))
        .collect();
    for room_id in get_room_ids(host).await? {
        let Some(stored) = get_stored_tree(host, &room_id).await? else {
            continue;
        };
        let meta = get_meta(host, &room_id).await?;
        migrate_room(host, &room_id, meta.as_ref(), &stored, &metas).await?;
    }
    Ok(())
}

async fn migrate_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    meta: Option<&RoomMeta>,
    stored: &StoredRoomTree,
    metas: &HashMap<String, SessionMeta>,
) -> Result<(), HostError> {
    let mut had_legacy = false;
    for rec in stored.sessions.values() {
        if rec.legacy_parent.is_some() {
            had_legacy = true;
        }
        migrate_record(host, meta, rec, metas.get(&rec.id)).await?;
    }
    if had_legacy {
        put_kv(host, NS_TREE, &room_key(room_id), stored).await?;
    }
    Ok(())
}

async fn migrate_record<H: Host + ?Sized>(
    host: &H,
    meta: Option<&RoomMeta>,
    rec: &StoredSessionRecord,
    existing: Option<&SessionMeta>,
) -> Result<(), HostError> {
    let legacy = rec
        .legacy_parent
        .as_ref()
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    if let Some(parent_id) = legacy {
        let matches = existing.is_some_and(|m| {
            m.parent_session_id.as_deref() == Some(parent_id) && m.is_subagent()
        });
        if !matches {
            create_child(host, &rec.id, &rec.name, parent_id).await?;
        }
        return Ok(());
    }
    if existing.is_none() {
        let title = match meta {
            Some(room) if room.root_session_id == rec.id => root_title(&room.name, &rec.name),
            _ => rec.name.clone(),
        };
        create_root(host, &rec.id, &title).await?;
    }
    Ok(())
}

pub(crate) async fn assign_sharedfs<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    folder_id: Option<&str>,
) {
    let Some(folder_id) = folder_id.map(str::trim).filter(|f| !f.is_empty()) else {
        return;
    };
    let req = json!({ "session_id": session_id, "folder_id": folder_id });
    if let Err(err) = host.call("service.dyna_sharedfs", "assign", req).await
        && err.code != "service_not_found"
    {
        eprintln!(
            "warning: dyna.rooms sharedfs assign for {session_id} failed: {}: {}",
            err.code, err.message
        );
    }
}

pub(crate) async fn migrate_room_folders<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    for room_id in get_room_ids(host).await? {
        let Some(mut meta) = get_meta(host, &room_id).await? else {
            continue;
        };
        if meta.folder_id.as_deref().is_some_and(|f| !f.trim().is_empty()) {
            continue;
        }
        meta.folder_id = Some(room_id.clone());
        put_kv(host, NS_META, &room_key(&room_id), &meta).await?;
        let Some(stored) = get_stored_tree(host, &room_id).await? else {
            continue;
        };
        for rec in stored.sessions.values() {
            if rec.state != SessionState::Closed {
                assign_sharedfs(host, &rec.id, Some(&room_id)).await;
            }
        }
    }
    Ok(())
}
