use std::collections::HashMap;

use dyna_room::tree::{Node, Tree};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{LINK_SERVICE, RESP_SERVICE, ROOMS_SERVICE, SERVICE, SHELL_LOCAL_SERVICE, SUBS_SERVICE};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionRecord {
    pub id: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub parent_only_messaging: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RoomSessionSummary {
    pub session: RoomSessionRecord,
    #[allow(dead_code)]
    #[serde(default)]
    pub depth: usize,
    #[allow(dead_code)]
    #[serde(default)]
    pub busy: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListSessionsRes {
    #[serde(default)]
    pub sessions: Vec<RoomSessionSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct StartSessionRes {
    pub session: RoomSessionRecord,
}

#[derive(Debug, Clone)]
pub(crate) struct RoomTreeInfo {
    pub tree: Tree,
    pub sessions: HashMap<String, RoomSessionSummary>,
}

pub(crate) struct WorkerSessionSpec<'a> {
    pub room_id: &'a str,
    pub name: &'a str,
    pub parent_session_id: &'a str,
    pub profile: &'a str,
    pub brief: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) async fn register_link_allowlist<H: Host + ?Sized>(host: &H) {
    let req = json!({
        "service": SERVICE,
        "methods": ["link_workflow"]
    });
    let _ = host.call(LINK_SERVICE, "allow", req).await;
}

pub(crate) async fn load_room_tree<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomTreeInfo, HostError> {
    let res: ListSessionsRes = call_json(
        host,
        ROOMS_SERVICE,
        "list_sessions",
        &json!({ "room_id": room_id }),
    )
    .await?;
    let mut nodes = Vec::with_capacity(res.sessions.len());
    let mut sessions = HashMap::with_capacity(res.sessions.len());
    for entry in res.sessions {
        if entry.session.state != "closed" {
            nodes.push(Node {
                id: entry.session.id.clone(),
                parent: entry.session.parent.clone(),
                host: String::new(),
            });
        }
        sessions.insert(entry.session.id.clone(), entry);
    }
    Ok(RoomTreeInfo {
        tree: Tree::new(nodes),
        sessions,
    })
}

pub(crate) async fn start_run_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    name: &str,
    parent: Option<&str>,
    profile: &str,
) -> Result<String, HostError> {
    let req = json!({
        "room_id": room_id,
        "name": name,
        "parent": parent,
        "profile": profile,
        "brief": "",
        "parent_only_messaging": true,
        "handler_service": SERVICE
    });
    let res: StartSessionRes = call_json(host, ROOMS_SERVICE, "start_session", &req).await?;
    Ok(res.session.id)
}

pub(crate) async fn start_worker_session<H: Host + ?Sized>(
    host: &H,
    spec: WorkerSessionSpec<'_>,
) -> Result<String, HostError> {
    let req = json!({
        "room_id": spec.room_id,
        "name": spec.name,
        "parent": spec.parent_session_id,
        "profile": spec.profile,
        "brief": spec.brief,
        "isolated_context": true,
        "step_budget": 1
    });
    let res: StartSessionRes = call_json(host, ROOMS_SERVICE, "start_session", &req).await?;
    Ok(res.session.id)
}

pub(crate) async fn close_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    let req = json!({
        "room_id": room_id,
        "session_id": session_id
    });
    match call_void(host, ROOMS_SERVICE, "close_session", &req).await {
        Ok(()) => Ok(()),
        Err(err) if matches!(err.code.as_str(), "not_found" | "session_closed") => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn steer_session<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    text: &str,
) -> Result<(), HostError> {
    let req = json!({
        "room_id": room_id,
        "session_id": session_id,
        "text": text
    });
    call_void(host, ROOMS_SERVICE, "steer_session", &req).await
}

pub(crate) async fn set_session_paused<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    paused: bool,
) -> Result<(), HostError> {
    let req = json!({
        "room_id": room_id,
        "session_id": session_id,
        "paused": paused
    });
    match call_void(host, ROOMS_SERVICE, "set_session_paused", &req).await {
        Ok(()) => Ok(()),
        Err(err) if matches!(err.code.as_str(), "not_found" | "session_closed") => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn post_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    target_session_id: Option<&str>,
    text: &str,
) {
    if room_id.is_empty() || text.is_empty() {
        return;
    }
    let req = json!({
        "room_id": room_id,
        "target_session_id": target_session_id,
        "text": text
    });
    let _ = host.call(ROOMS_SERVICE, "post_notice", req).await;
}

pub(crate) async fn hold_workflow<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    run_id: &str,
    label: &str,
) {
    if session_id.is_empty() {
        return;
    }
    let req = json!({
        "session_id": session_id,
        "kind": "workflow",
        "id": run_id,
        "label": label
    });
    let _ = host.call(RESP_SERVICE, "hold", req).await;
}

pub(crate) async fn progress_workflow<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    run_id: &str,
) {
    if session_id.is_empty() {
        return;
    }
    let req = json!({
        "session_id": session_id,
        "kind": "workflow",
        "id": run_id
    });
    let _ = host.call(RESP_SERVICE, "progress", req).await;
}

pub(crate) async fn release_workflow<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    run_id: &str,
) {
    if session_id.is_empty() {
        return;
    }
    let req = json!({
        "session_id": session_id,
        "kind": "workflow",
        "id": run_id
    });
    let _ = host.call(RESP_SERVICE, "release", req).await;
}

pub(crate) async fn sub_state_get<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    key: &str,
) -> Result<Value, HostError> {
    let req = json!({
        "id": sub_id,
        "key": key
    });
    let res = host.call(SUBS_SERVICE, "state", req).await?;
    Ok(res.get("value").cloned().unwrap_or(Value::Null))
}

pub(crate) async fn sub_state_set<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    key: &str,
    value: Value,
) -> Result<(), HostError> {
    let req = json!({
        "id": sub_id,
        "key": key,
        "value": value
    });
    let _ = host.call(SUBS_SERVICE, "state", req).await?;
    Ok(())
}

pub(crate) async fn exec_workspace_command<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    command: &str,
    cwd: Option<&str>,
) -> Result<CommandOutput, HostError> {
    let req = json!({
        "session_id": session_id,
        "command": command,
        "cwd": cwd
    });
    let raw = match host.call(services::RUNTIMES, "exec", req.clone()).await {
        Ok(val) => val,
        Err(err) if err.code == "service_not_found" => {
            host.call(SHELL_LOCAL_SERVICE, "exec", req).await?
        }
        Err(err) => return Err(err),
    };
    let exit_code = raw
        .get("exit_code")
        .or_else(|| raw.get("exitCode"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let stdout = raw
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stderr = raw
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
    })
}
