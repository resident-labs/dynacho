use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json};
use crate::manifest::GITHUB_SERVICE;

pub(crate) const REPO_PATTERN_PROBLEM: &str =
    "Use owner/name with letters, digits, dots, underscores or hyphens.";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct RoomRepo {
    pub repo: String,
    #[serde(default)]
    pub pr_events: bool,
}

#[derive(Serialize)]
struct ListReposReq<'a> {
    room_id: &'a str,
}

#[derive(Deserialize)]
struct ListReposRes {
    #[serde(default)]
    repos: Vec<RoomRepo>,
}

#[derive(Serialize)]
struct RegisterRepoReq<'a> {
    repo: &'a str,
    room_id: &'a str,
    pr_events: bool,
}

#[derive(Serialize)]
struct UnregisterRepoReq<'a> {
    repo: &'a str,
    room_id: &'a str,
}

pub(crate) fn parse_repo(raw: &str) -> Result<String, &'static str> {
    let repo = raw.trim();
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(REPO_PATTERN_PROBLEM);
    };
    if !valid_part(owner) || !valid_part(name) {
        return Err(REPO_PATTERN_PROBLEM);
    }
    Ok(repo.to_owned())
}

fn valid_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) async fn list<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Vec<RoomRepo>, HostError> {
    let req = ListReposReq { room_id };
    let res: ListReposRes = call_json(host, GITHUB_SERVICE, "list_repos", &req).await?;
    Ok(res.repos)
}

pub(crate) async fn register<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
    pr_events: bool,
) -> Result<(), HostError> {
    let req = RegisterRepoReq {
        repo,
        room_id,
        pr_events,
    };
    call_json::<_, _, Value>(host, GITHUB_SERVICE, "register_repo", &req).await?;
    Ok(())
}

pub(crate) async fn unregister<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    let req = UnregisterRepoReq { repo, room_id };
    call_json::<_, _, Value>(host, GITHUB_SERVICE, "unregister_repo", &req).await?;
    Ok(())
}
