use dyna_room::repo::valid_repo;
use nacho_contracts::compute::UnpinSessionReq;
use nacho_contracts::runtime::METHOD_UNPIN_COMPUTE;
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void};
use crate::store;

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    mut input: Value,
) -> Result<Value, HostError> {
    let Some(session_id) = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(input);
    };
    let Some(room_id) = store::get_session_room(host, session_id).await? else {
        return Ok(input);
    };
    let repos = room_repos(host, &room_id).await?;
    if repos.is_empty() {
        return Ok(input);
    }
    let content = format!("Configured room repositories: {}", repos.join(", "));
    if let Some(sections) = input.get_mut("sections").and_then(Value::as_array_mut) {
        sections.push(json!({
            "id": "dyna.rooms.repos",
            "title": "Room repositories",
            "content": content,
        }));
    }
    Ok(input)
}

async fn room_repos<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<Vec<String>, HostError> {
    let Some(meta) = store::get_meta(host, room_id).await? else {
        return Ok(Vec::new());
    };
    let mut repos: Vec<String> = meta
        .repos
        .into_iter()
        .filter(|r| valid_repo(&r.repo))
        .map(|r| r.repo)
        .collect();
    repos.sort();
    Ok(repos)
}

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let req = UnpinSessionReq {
        session_id: session_id.to_owned(),
    };
    call_void(host, services::RUNTIMES, METHOD_UNPIN_COMPUTE, &req).await
}
