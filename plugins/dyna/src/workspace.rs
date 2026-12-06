use dyna_room::repo::valid_repo;
use nacho_contracts::agent::ClearReq;
use sandbox_binding::{
    LookupError, METHOD_SANDBOX_ENSURE, SandboxEnsureReq, SandboxEnsureRes, bound_runtime_id,
    bound_service, registered_runtime_service,
};
use serde_json::{Value, json};

use crate::api::RoomsState;
use crate::fold::load_session;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::TOPIC_WORKSPACE_PREPARE;
use crate::store;

pub(crate) async fn ensure_workspace_ready<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    let Ok(Some(sandbox_service)) = bound_service(
        |svc, method, input| host.call(svc, method, input),
        session_id,
    )
    .await
    else {
        return Ok(false);
    };
    let ensure_req = SandboxEnsureReq {
        session_id: session_id.to_owned(),
    };
    let ensured: SandboxEnsureRes =
        call_json(host, &sandbox_service, METHOD_SANDBOX_ENSURE, &ensure_req).await?;
    if !ensured.ready {
        let detail = ensured
            .detail
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("sandbox is not ready");
        return Err(HostError::new("sandbox_not_ready", detail));
    }
    let has_box_id = ensured
        .instance_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());
    let repos = room_repos(host, room_id).await?;
    let box_key = prepared_box_key(&ensured, &repos);
    {
        let rt = load_session(state, host, room_id, session_id).await?;
        if rt.value.prepared_box.as_deref() == Some(box_key.as_str()) {
            return Ok(has_box_id);
        }
    }
    let session_name = session_name_in_room(host, room_id, session_id).await;
    let payload = json!({
        "session_id": session_id,
        "room_id": room_id,
        "session_name": session_name,
        "repos": repos,
    });
    let outcome = host
        .emit_intercept(TOPIC_WORKSPACE_PREPARE, payload)
        .await?;
    let confirmed = repos.is_empty()
        || outcome.get("prepared").and_then(Value::as_bool) == Some(true);
    if confirmed {
        let mut rt = load_session(state, host, room_id, session_id).await?;
        rt.value.prepared_box = Some(box_key);
        rt.save(host).await?;
    }
    Ok(has_box_id)
}

fn prepared_box_key(ensured: &SandboxEnsureRes, repos: &[String]) -> String {
    let base = match ensured
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => format!("{}:{id}", ensured.runtime_id),
        None => ensured.runtime_id.clone(),
    };
    if repos.is_empty() {
        base
    } else {
        format!("{base}|{}", repos.join(","))
    }
}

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
    let Ok(Some(_)) = bound_service(
        |svc, method, input| host.call(svc, method, input),
        session_id,
    )
    .await
    else {
        return Ok(input);
    };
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
    let call = |svc: &'static str, method: &'static str, input| host.call(svc, method, input);
    let lookup_error = |err| match err {
        LookupError::Call(err) => err,
        LookupError::Decode(err) => HostError::new("deserialize", err.to_string()),
    };
    let binding = match bound_runtime_id(call, session_id).await {
        Err(LookupError::Call(err)) if err.code == "service_not_found" => return Ok(()),
        result => result.map_err(lookup_error)?,
    };
    let Some(runtime_id) = binding else {
        return Ok(());
    };
    let service = registered_runtime_service(call, &runtime_id)
        .await
        .map_err(lookup_error)?
        .ok_or_else(|| HostError::new("runtime_not_registered", runtime_id))?;
    let request = ClearReq {
        session_id: session_id.to_owned(),
    };
    call_void(host, &service, "clear", &request).await
}

async fn session_name_in_room<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> String {
    store::get_tree(host, room_id)
        .await
        .ok()
        .flatten()
        .and_then(|tree| tree.sessions.get(session_id).map(|s| s.name.clone()))
        .unwrap_or_else(|| session_id.to_owned())
}
