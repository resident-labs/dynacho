use dyna_room::types::{Principal, SessionState};
use nacho_contracts::llm::ModelConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{RoomsState, run_approved};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::ID;
use crate::models::{RoomTree, SessionRecord};
use crate::ops::{ExecuteApprovedReq, StartSessionReq, resolve_session_id};
use crate::store::{self, NS_TREE, put_kv, room_key};
use crate::ui;

pub(crate) const PROFILES_SERVICE: &str = "service.dyna_profiles";
pub(crate) const SET_PROFILE_KIND: &str = "session.set_profile";

#[derive(Debug, Deserialize)]
pub(crate) struct TurnModel {
    pub model_config: ModelConfig,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub context_window: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RoomDefaultRes {
    #[serde(default)]
    profile: Option<String>,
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
    let tree = store::get_tree(host, &room_id).await?.ok_or_else(missing)?;
    tree.sessions.get(session_id).cloned().ok_or_else(missing)
}

async fn room_default<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<Option<String>, HostError> {
    let res: RoomDefaultRes = call_json(
        host,
        PROFILES_SERVICE,
        "get_room_default",
        &json!({ "room_id": room_id }),
    )
    .await?;
    Ok(res.profile.filter(|name| !name.trim().is_empty()))
}

pub(crate) async fn turn_model<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<TurnModel, HostError> {
    let record = get_session(host, session_id).await?;
    let own = record.profile.trim();
    let name = if own.is_empty() {
        room_default(host, &record.room_id).await?
    } else {
        Some(own.to_owned())
    };
    let name = name.ok_or_else(|| {
        HostError::new(
            "no_profile",
            format!(
                "session {session_id} has no profile and its room has no default; pick one in the session's About panel, or set the room's default in Settings > Profiles"
            ),
        )
    })?;
    call_json(host, PROFILES_SERVICE, "resolve", &json!({ "name": name })).await
}

pub(crate) async fn with_start_profile<H: Host + ?Sized>(
    host: &H,
    caller: &Principal,
    mut req: StartSessionReq,
) -> Result<StartSessionReq, HostError> {
    if req.profile.trim().is_empty() {
        let inherited = match caller {
            Principal::Session { session } => store::get_tree(host, &req.room_id)
                .await
                .ok()
                .flatten()
                .and_then(|tree| tree.sessions.get(session).map(|s| s.profile.clone())),
            _ => room_default(host, &req.room_id).await.ok().flatten(),
        };
        req.profile = inherited.unwrap_or_default();
    }
    require_known(host, &req.profile).await?;
    Ok(req)
}

pub(crate) async fn require_known<H: Host + ?Sized>(
    host: &H,
    profile: &str,
) -> Result<(), HostError> {
    if !profile.trim().is_empty() {
        call_json::<_, _, Value>(host, PROFILES_SERVICE, "get", &json!({ "name": profile }))
            .await?;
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
    call_json::<_, _, Value>(host, PROFILES_SERVICE, "get", &json!({ "name": profile })).await?;
    write_profile(state, host, &req.room_id, &target, &profile).await?;
    ui::emit_ui_updated(host, "session_profile_changed").await;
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
) -> Result<(), HostError> {
    let _room = state.gate(&room_key(room_id)).hold_owned().await;
    let mut tree = load_tree(host, room_id).await?;
    if let Some(rec) = tree.sessions.get_mut(session_id) {
        profile.clone_into(&mut rec.profile);
    }
    put_kv(host, NS_TREE, &room_key(room_id), &tree).await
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
