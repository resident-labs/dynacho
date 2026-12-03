use dyna_room::types::{Principal, SessionState};
use nacho_contracts::llm::ModelConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{RoomsState, run_approved};
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::ID;
use crate::models::{RoomTree, SessionRecord};
use crate::ops::{ExecuteApprovedReq, StartSessionReq, resolve_session_id};
use crate::redraw;
use crate::session_meta;
use crate::store::{self, put_tree, room_key};

pub(crate) use crate::manifest::TOPIC_PROFILES_LOOKUP;
pub(crate) const SET_PROFILE_KIND: &str = "session.set_profile";

#[derive(Debug, Deserialize)]
pub(crate) struct TurnModel {
    pub model_config: ModelConfig,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub runtime_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SetProfileReq {
    pub room_id: String,
    pub session_id: String,
    pub profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SetProfileRes {
    pub session_id: String,
    pub profile: String,
}

pub(crate) async fn get_session<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<SessionRecord, HostError> {
    let missing = || HostError::new("not_found", format!("session '{session_id}' not found"));
    let room_id = store::get_session_room(host, session_id)
        .await?
        .ok_or_else(missing)?;
    let stored = store::get_stored_tree(host, &room_id)
        .await?
        .ok_or_else(missing)?;
    let rec = stored.sessions.get(session_id).cloned().ok_or_else(missing)?;
    let room = store::get_meta(host, &room_id).await?.ok_or_else(missing)?;
    let parent = session_meta::get_parent(host, session_id, &room.root_session_id).await?;
    Ok(rec.into_record(parent))
}

pub(crate) async fn turn_model<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<TurnModel, HostError> {
    let missing = || HostError::new("not_found", format!("session '{session_id}' not found"));
    let room_id = store::get_session_room(host, session_id)
        .await?
        .ok_or_else(missing)?;
    let stored = store::get_stored_tree(host, &room_id)
        .await?
        .ok_or_else(missing)?;
    let record = stored.sessions.get(session_id).ok_or_else(missing)?;
    let name = record.profile.trim();
    if name.is_empty() {
        return Err(no_profile(session_id));
    }
    resolve_profile(host, name).await
}

pub(crate) async fn resolve_profile<H: Host + ?Sized>(
    host: &H,
    name: &str,
) -> Result<TurnModel, HostError> {
    let val = host
        .emit_intercept(
            TOPIC_PROFILES_LOOKUP,
            json!({ "method": "resolve", "name": name }),
        )
        .await?;
    decode(val).map_err(|_| {
        HostError::new(
            "service_not_found",
            format!("profile lookup for '{name}' was not handled"),
        )
    })
}

fn no_profile(session_id: &str) -> HostError {
    HostError::new(
        "no_profile",
        format!("session {session_id} has no profile; set one with the session tool's set_profile"),
    )
}

pub(crate) async fn check_start_profile<H: Host + ?Sized>(
    host: &H,
    req: &StartSessionReq,
) -> Result<(), HostError> {
    let name = req.profile.trim();
    if name.is_empty() {
        return Err(HostError::new(
            "invalid_args",
            "name and profile are required",
        ));
    }
    require_known(host, name).await
}

pub(crate) async fn require_known<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<(), HostError> {
    let val = host
        .emit_intercept(
            TOPIC_PROFILES_LOOKUP,
            json!({ "method": "get", "name": profile }),
        )
        .await?;
    if val.get("profile").is_none() {
        return Err(HostError::new(
            "service_not_found",
            format!("profile lookup for '{profile}' was not handled"),
        ));
    }
    Ok(())
}

pub(crate) async fn set_profile<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    caller: Principal,
    req: SetProfileReq,
    pre_approved: bool,
) -> Result<SetProfileRes, HostError> {
    let profile = req.profile.trim().to_owned();
    if profile.is_empty() {
        return Err(HostError::new(
            "invalid_args",
            "set_profile needs a profile name",
        ));
    }
    let tree = load_tree(host, &req.room_id).await?;
    let target = open_target(&tree, &req.session_id)?;
    if !pre_approved && needs_approval(&tree, &caller, &target)? {
        return run_approved(host, SET_PROFILE_KIND, &req.room_id, &caller, &req).await;
    }
    require_known(host, &profile).await?;
    let updated = write_profile(state, host, &req.room_id, &target, &profile).await?;
    if let Some(sess) = updated {
        let room_runtime = crate::ops::get_room(host, &req.room_id)
            .await
            .ok()
            .and_then(|meta| meta.runtime);
        crate::runtime_route::rebind_session_runtime(
            host,
            &sess,
            room_runtime.as_deref(),
            state.config.remote_runtime.as_deref(),
        )
        .await;
    }
    redraw::emit_ui_updated(host, "session_profile_changed").await;
    Ok(SetProfileRes {
        session_id: target,
        profile,
    })
}

fn open_target(tree: &RoomTree, id_or_name: &str) -> Result<String, HostError> {
    let target = resolve_session_id(tree, id_or_name)
        .ok_or_else(|| HostError::new("not_found", "session not found"))?;
    let closed = tree
        .sessions
        .get(&target)
        .is_none_or(|s| s.state == SessionState::Closed);
    if closed {
        return Err(HostError::new(
            "session_closed",
            "cannot change a closed session's profile",
        ));
    }
    Ok(target)
}

fn needs_approval(tree: &RoomTree, caller: &Principal, target: &str) -> Result<bool, HostError> {
    if matches!(caller, Principal::Owner) {
        return Ok(false);
    }
    if caller.session_id() != Some(target) && !tree.tree().can_manage(caller, target) {
        return Err(HostError::new(
            "forbidden",
            "caller cannot manage target session",
        ));
    }
    Ok(true)
}

async fn write_profile<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    profile: &str,
) -> Result<Option<SessionRecord>, HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    let mut tree = load_tree(host, room_id).await?;
    let updated = if let Some(rec) = tree.sessions.get_mut(session_id) {
        profile.clone_into(&mut rec.profile);
        Some(rec.clone())
    } else {
        None
    };
    put_tree(host, room_id, &tree).await?;
    Ok(updated)
}

async fn load_tree<H: Host + ?Sized>(host: &H, room_id: &str) -> Result<RoomTree, HostError> {
    store::get_tree(host, room_id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("room '{room_id}' not found")))
}

pub(crate) async fn execute_approved<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if req.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!(
                "execute_approved requested_by '{}' is not '{ID}'",
                req.requested_by
            ),
        ));
    }
    let mut parsed: SetProfileReq = decode(req.args)?;
    parsed.room_id = req.room_id;
    encode(&set_profile(state, host, req.actor, parsed, true).await?)
}
