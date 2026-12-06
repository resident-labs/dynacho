use std::collections::BTreeMap;

pub(crate) use dyna_room::api::SetPausedReq;
use dyna_room::repo::valid_repo;
use dyna_room::types::SessionState;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::manifest::{TOPIC_ROOM_PAUSED, TOPIC_ROOM_REPOS_UPDATED};
use crate::models::{RoomMeta, RoomRepo};
use crate::ops;
use crate::redraw;
use crate::store::{self, NS_META, room_key};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UpdateRoomReq {
    pub room_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub approval_required: Option<bool>,
}

pub(crate) async fn update_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UpdateRoomReq,
) -> Result<RoomMeta, HostError> {
    let name = req.name.as_deref().map(str::trim);
    if name == Some("") {
        return Err(HostError::new("invalid_name", "a room needs a name"));
    }
    let meta = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        if let Some(name) = name {
            name.clone_into(&mut meta.name);
        }
        if let Some(approval_required) = req.approval_required {
            meta.approval_required = approval_required;
        }
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        meta
    };
    redraw::emit_ui_updated(host, "room_updated").await;
    Ok(meta)
}

pub(crate) async fn set_paused<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetPausedReq,
) -> Result<RoomMeta, HostError> {
    let (meta, was_paused) = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let was_paused = meta.paused;
        meta.paused = req.paused;
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        (meta, was_paused)
    };
    if was_paused && !meta.paused {
        let tree = ops::load_tree(host, &meta.id).await?;
        for sess in tree.sessions.values() {
            if sess.state == SessionState::Open && !sess.has_handler() {
                host.spawn_wake(meta.id.clone(), sess.id.clone());
            }
        }
    }
    redraw::emit_ui_updated(host, "room_paused").await;
    let event = json!({ "room_id": meta.id, "paused": meta.paused });
    let _ = host.emit(TOPIC_ROOM_PAUSED, event).await;
    Ok(meta)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRoomRuntimeReq {
    pub room_id: String,
    #[serde(default)]
    pub runtime: Option<String>,
}

pub(crate) async fn set_room_runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetRoomRuntimeReq,
) -> Result<RoomMeta, HostError> {
    let runtime = crate::runtime_route::normalize_runtime(req.runtime.as_deref());
    let _ = crate::runtime_route::resolve_target_runtime(host, runtime.as_deref()).await?;
    let meta = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        meta.runtime = runtime;
        store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        meta
    };
    redraw::emit_ui_updated(host, "room_updated").await;
    Ok(meta)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetSessionRuntimeReq {
    pub room_id: String,
    pub session_id: String,
    #[serde(default)]
    pub runtime: Option<String>,
}

pub(crate) async fn set_session_runtime<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetSessionRuntimeReq,
) -> Result<crate::models::SessionRecord, HostError> {
    let runtime = crate::runtime_route::normalize_runtime(req.runtime.as_deref());
    let updated = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let meta = ops::get_room(host, &req.room_id).await?;
        let mut tree = ops::load_tree(host, &req.room_id).await?;
        let Some(sess) = tree.sessions.get_mut(&req.session_id) else {
            return Err(HostError::new("not_found", "session not found"));
        };
        if sess.state == SessionState::Closed {
            return Err(HostError::new(
                "session_closed",
                "cannot change runtime on a closed session",
            ));
        }
        crate::runtime_route::bind_session_runtime(
            host,
            &req.session_id,
            runtime.as_deref(),
            meta.runtime.as_deref(),
        )
        .await?;
        sess.runtime = runtime;
        let updated = sess.clone();
        store::put_tree(host, &req.room_id, &tree).await?;
        updated
    };
    redraw::emit_ui_updated(host, "session_runtime_changed").await;
    Ok(updated)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RegisterRepoReq {
    pub room_id: String,
    pub repo: String,
    #[serde(default)]
    pub pr_events: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRepoPrEventsReq {
    pub room_id: String,
    pub repo: String,
    pub pr_events: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UnregisterRepoReq {
    pub room_id: String,
    pub repo: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ListReposReq {
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoomRepoInfo {
    pub repo: String,
    pub room_id: String,
    pub pr_events: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListReposRes {
    pub repos: Vec<RoomRepoInfo>,
}

const LEGACY_GITHUB_NS: &str = "dyna.github";
const LEGACY_GITHUB_REPOS_KEY: &str = "repos";
const LEGACY_REPOS_MIGRATED_KEY: &str = "migration:legacy_github_repos_v1";

#[derive(Debug, Clone, Deserialize)]
struct LegacyRegisteredRepo {
    pub repo: String,
    pub room_id: String,
    #[serde(default)]
    pub pr_events: bool,
}

pub(crate) async fn migrate_legacy_repos<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
) -> Result<usize, HostError> {
    if store::get_kv::<_, bool>(host, store::NS_INDEX, LEGACY_REPOS_MIGRATED_KEY)
        .await?
        .unwrap_or(false)
    {
        return Ok(0);
    }
    let Some(legacy) = store::get_kv::<_, BTreeMap<String, LegacyRegisteredRepo>>(
        host,
        LEGACY_GITHUB_NS,
        LEGACY_GITHUB_REPOS_KEY,
    )
    .await?
    else {
        store::put_kv(host, store::NS_INDEX, LEGACY_REPOS_MIGRATED_KEY, &true).await?;
        return Ok(0);
    };
    let mut by_room: BTreeMap<String, Vec<RoomRepo>> = BTreeMap::new();
    for entry in legacy.into_values() {
        if valid_repo(&entry.repo) && !entry.room_id.trim().is_empty() {
            by_room.entry(entry.room_id).or_default().push(RoomRepo {
                repo: entry.repo,
                pr_events: entry.pr_events,
            });
        }
    }
    let mut migrated = 0usize;
    for (room_id, entries) in by_room {
        migrated += merge_legacy_room_repos(state, host, &room_id, entries).await?;
    }
    store::put_kv(host, store::NS_INDEX, LEGACY_REPOS_MIGRATED_KEY, &true).await?;
    Ok(migrated)
}

async fn merge_legacy_room_repos<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    entries: Vec<RoomRepo>,
) -> Result<usize, HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    let Some(mut meta) = store::get_meta(host, room_id).await? else {
        return Ok(0);
    };
    let mut added = 0usize;
    let mut changed = false;
    for entry in entries {
        if let Some(existing) = meta
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&entry.repo))
        {
            if entry.pr_events && !existing.pr_events {
                existing.pr_events = true;
                changed = true;
            }
        } else {
            meta.repos.push(entry);
            added += 1;
            changed = true;
        }
    }
    if changed {
        meta.repos.sort_by(|a, b| a.repo.cmp(&b.repo));
        store::put_kv(host, NS_META, &room_key(room_id), &meta).await?;
        let verified = store::get_meta(host, room_id).await?.ok_or_else(|| {
            HostError::new("migration_verify", format!("room {room_id} missing after migration"))
        })?;
        for expected in &meta.repos {
            let ok = verified.repos.iter().any(|actual| {
                actual.repo.eq_ignore_ascii_case(&expected.repo)
                    && (!expected.pr_events || actual.pr_events)
            });
            if !ok {
                return Err(HostError::new(
                    "migration_verify",
                    format!("repo {} not persisted for room {room_id}", expected.repo),
                ));
            }
        }
    }
    Ok(added)
}

pub(crate) async fn register_repo<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: RegisterRepoReq,
) -> Result<RoomMeta, HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    let (meta, changed) = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let changed = upsert_room_repo(&mut meta.repos, req.repo, req.pr_events);
        if changed {
            store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        }
        (meta, changed)
    };
    if changed {
        redraw::emit_ui_updated(host, "room_updated").await;
        let _ = host
            .emit(TOPIC_ROOM_REPOS_UPDATED, json!({ "room_id": meta.id }))
            .await;
    }
    Ok(meta)
}

fn upsert_room_repo(repos: &mut Vec<RoomRepo>, repo: String, pr_events: Option<bool>) -> bool {
    if let Some(existing) = repos.iter_mut().find(|r| r.repo.eq_ignore_ascii_case(&repo)) {
        let Some(next) = pr_events else {
            return false;
        };
        if existing.pr_events == next {
            return false;
        }
        existing.pr_events = next;
        return true;
    }
    repos.push(RoomRepo {
        repo,
        pr_events: pr_events.unwrap_or(false),
    });
    repos.sort_by(|a, b| a.repo.cmp(&b.repo));
    true
}

pub(crate) async fn set_repo_pr_events<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: SetRepoPrEventsReq,
) -> Result<RoomMeta, HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    let (meta, changed) = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let Some(existing) = meta
            .repos
            .iter_mut()
            .find(|r| r.repo.eq_ignore_ascii_case(&req.repo))
        else {
            return Err(HostError::new("not_found", "repository is not registered"));
        };
        let changed = existing.pr_events != req.pr_events;
        if changed {
            existing.pr_events = req.pr_events;
            store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        }
        (meta, changed)
    };
    if changed {
        redraw::emit_ui_updated(host, "room_updated").await;
        let _ = host
            .emit(TOPIC_ROOM_REPOS_UPDATED, json!({ "room_id": meta.id }))
            .await;
    }
    Ok(meta)
}

pub(crate) async fn unregister_repo<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: UnregisterRepoReq,
) -> Result<RoomMeta, HostError> {
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    let (meta, changed) = {
        let _room = state.gate(&room_key(&req.room_id)).hold_owned().await;
        let mut meta = ops::get_room(host, &req.room_id).await?;
        let before = meta.repos.len();
        meta.repos
            .retain(|r| !r.repo.eq_ignore_ascii_case(&req.repo));
        let changed = meta.repos.len() != before;
        if changed {
            store::put_kv(host, NS_META, &room_key(&req.room_id), &meta).await?;
        }
        (meta, changed)
    };
    if changed {
        redraw::emit_ui_updated(host, "room_updated").await;
        let _ = host
            .emit(TOPIC_ROOM_REPOS_UPDATED, json!({ "room_id": meta.id }))
            .await;
    }
    Ok(meta)
}

pub(crate) async fn list_repos<H: Host + ?Sized>(
    host: &H,
    req: ListReposReq,
) -> Result<ListReposRes, HostError> {
    let mut repos = Vec::new();
    let room_id = req.room_id.trim();
    if room_id.is_empty() {
        for id in store::get_room_ids(host).await? {
            if let Some(meta) = store::get_meta(host, &id).await? {
                extend_repo_info(&mut repos, &meta);
            }
        }
    } else {
        let meta = ops::get_room(host, room_id).await?;
        extend_repo_info(&mut repos, &meta);
    }
    Ok(ListReposRes { repos })
}

fn extend_repo_info(out: &mut Vec<RoomRepoInfo>, meta: &RoomMeta) {
    for entry in &meta.repos {
        out.push(RoomRepoInfo {
            repo: entry.repo.clone(),
            room_id: meta.id.clone(),
            pr_events: entry.pr_events,
        });
    }
}
