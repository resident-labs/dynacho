use std::collections::{BTreeMap, BTreeSet};

use dyna_github_core::{RoomPrWatch, valid_repo};
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::host::{Host, HostError};
use crate::manifest::{KEY_REPOS, KEY_ROOM_WATCHES};
use crate::ops::{Principal, resolve_list_room};
use crate::store::{RegisteredRepo, load_repos, load_room_watches, put_kv};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RegisterRepoReq {
    pub repo: String,
    pub room_id: String,
    #[serde(default)]
    pub pr_events: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRepoPrEventsReq {
    pub repo: String,
    #[serde(default)]
    pub room_id: String,
    pub pr_events: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UnregisterRepoReq {
    pub repo: String,
    #[serde(default)]
    pub room_id: String,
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

fn resolve_repo_entry(
    repos: &BTreeMap<String, RegisteredRepo>,
    repo: &str,
) -> Option<(String, RegisteredRepo)> {
    if let Some(existing) = repos.get(repo) {
        return Some((repo.to_owned(), existing.clone()));
    }
    repos
        .iter()
        .find(|(_, r)| r.repo.eq_ignore_ascii_case(repo))
        .map(|(k, r)| (k.clone(), r.clone()))
}

async fn save_repo_and_sync_watches(
    host: &dyn Host,
    repos: &BTreeMap<String, RegisteredRepo>,
    key: &str,
) -> Result<(), HostError> {
    put_kv(host, KEY_REPOS, repos).await?;
    let mut watches = load_room_watches(host).await?;
    if sync_repo_watches(&mut watches, key, repos.get(key)) {
        put_kv(host, KEY_ROOM_WATCHES, &watches).await?;
    }
    Ok(())
}

pub(crate) async fn register_repo(
    host: &dyn Host,
    req: RegisterRepoReq,
) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    let reg_id = format!("reg_{}", host.now_ms());
    {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        if let Some(other) = repos
            .values()
            .find(|r| r.repo.eq_ignore_ascii_case(&req.repo) && r.room_id != req.room_id)
        {
            return Err(HostError::new(
                "conflict",
                format!(
                    "repository {} is already registered to room {}",
                    other.repo, other.room_id
                ),
            ));
        }
        let target_key = if let Some((key, existing)) = resolve_repo_entry(&repos, &req.repo) {
            let Some(pr_events) = req.pr_events else {
                return Ok(());
            };
            if existing.pr_events == pr_events {
                return Ok(());
            }
            repos.insert(key.clone(), RegisteredRepo { pr_events, ..existing });
            key
        } else {
            let reg = RegisteredRepo {
                repo: req.repo.clone(),
                room_id: req.room_id.clone(),
                registration: reg_id,
                pr_events: req.pr_events.unwrap_or(false),
            };
            repos.insert(req.repo.clone(), reg);
            req.repo.clone()
        };
        save_repo_and_sync_watches(host, &repos, &target_key).await?;
    }
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": req.room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn set_repo_pr_events(
    host: &dyn Host,
    req: SetRepoPrEventsReq,
) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        let Some((key, existing)) = resolve_repo_entry(&repos, &req.repo) else {
            return Err(HostError::new("not_found", "repository is not registered"));
        };
        if existing.room_id != req.room_id {
            return Err(HostError::new(
                "conflict",
                format!(
                    "repository {} is already registered to room {}",
                    existing.repo, existing.room_id
                ),
            ));
        }
        if existing.pr_events == req.pr_events {
            return Ok(());
        }
        repos.insert(
            key.clone(),
            RegisteredRepo {
                pr_events: req.pr_events,
                ..existing
            },
        );
        save_repo_and_sync_watches(host, &repos, &key).await?;
    }
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": req.room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn list_repos(
    host: &dyn Host,
    principal: &Principal,
    req: ListReposReq,
) -> Result<ListReposRes, HostError> {
    let target_room = resolve_list_room(principal, &req.room_id)?;
    let repos = load_repos(host).await?;
    let list = repos
        .into_values()
        .filter(|r| target_room.is_empty() || r.room_id == target_room)
        .map(|r| RoomRepoInfo {
            repo: r.repo,
            room_id: r.room_id,
            pr_events: r.pr_events,
        })
        .collect();
    Ok(ListReposRes { repos: list })
}

fn sync_repo_watches(
    watches: &mut BTreeMap<String, Vec<RoomPrWatch>>,
    repo: &str,
    reg: Option<&RegisteredRepo>,
) -> bool {
    let Some(reg) = reg.filter(|r| r.pr_events) else {
        return watches.remove(repo).is_some();
    };
    let list = watches.entry(repo.to_owned()).or_default();
    let before = list.len();
    list.retain(|w| w.room == reg.room_id);
    let mut changed = list.len() != before;
    if list.is_empty() {
        list.push(RoomPrWatch {
            room: reg.room_id.clone(),
            repo: repo.to_owned(),
            census_at: 0,
            rows: BTreeMap::new(),
        });
        changed = true;
    }
    changed
}

pub(crate) async fn unregister_repo(
    host: &dyn Host,
    req: UnregisterRepoReq,
) -> Result<(), HostError> {
    let removed_room = {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        let Some((key, existing)) = resolve_repo_entry(&repos, &req.repo) else {
            return Ok(());
        };
        if !req.room_id.is_empty() && existing.room_id != req.room_id {
            return Err(HostError::new(
                "conflict",
                format!(
                    "repository {} is already registered to room {}",
                    existing.repo, existing.room_id
                ),
            ));
        }
        repos.remove(&key);
        save_repo_and_sync_watches(host, &repos, &key).await?;
        Some(existing.room_id)
    };
    let room_id = if !req.room_id.is_empty() {
        req.room_id
    } else {
        removed_room.unwrap_or_default()
    };
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn reconcile_room_watches(host: &dyn Host) {
    let _hold = host.gate().hold().await;
    let (Ok(repos), Ok(mut watches)) = (load_repos(host).await, load_room_watches(host).await)
    else {
        host.log("warn", "could not read repos or room watches to reconcile them");
        return;
    };
    let mut changed = false;
    let names: BTreeSet<String> = repos.keys().chain(watches.keys()).cloned().collect();
    for repo in &names {
        changed |= sync_repo_watches(&mut watches, repo, repos.get(repo));
    }
    if changed && let Err(err) = put_kv(host, KEY_ROOM_WATCHES, &watches).await {
        host.log("warn", &format!("could not write reconciled room watches: {}", err.message));
    }
}
