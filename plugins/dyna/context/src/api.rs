#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::base::{self, Role, SessionFacts};
use crate::host::{Host, HostError, call_json, decode, encode};
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use crate::manifest::ID;
use crate::manifest::{SERVICE, SERVICE_ROOMS};
use crate::models::{
    ContextConfig, RoomListSessionsRes, RoomMeta, SessionRoomRes, SystemPromptPayload,
};
use crate::store;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) async fn drop_old_tools<H: Host + ?Sized>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        "set_config" => {
            let config: ContextConfig = decode(input)?;
            store::save_config(host, &config).await?;
            encode(&config)
        }
        "owner_clock" => {
            let config = store::load_config(host).await;
            Ok(json!({ "owner_utc_offset_minutes": config.owner_utc_offset_minutes }))
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {SERVICE}.{other}"),
        )),
    }
}

pub(crate) async fn on_system_prompt<H: Host + ?Sized>(
    host: &H,
    input: Value,
) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(input)?;
    if let Some(facts) = fetch_room_info(host, &payload.session_id).await {
        let config = store::load_config(host).await;
        payload.base = base::render(&facts, config.max_depth);
    }
    encode(&payload)
}

async fn fetch_room_info<H: Host + ?Sized>(host: &H, session_id: &str) -> Option<SessionFacts> {
    let room_req = json!({ "session_id": session_id });
    let room_id =
        call_json::<_, _, SessionRoomRes>(host, SERVICE_ROOMS, "get_session_room", &room_req)
            .await
            .ok()?
            .room_id?;
    let list_req = json!({ "room_id": &room_id });
    let list =
        call_json::<_, _, RoomListSessionsRes>(host, SERVICE_ROOMS, "list_sessions", &list_req)
            .await
            .ok()?;
    let me = list
        .sessions
        .iter()
        .find(|item| item.session.id == session_id)?;
    let parent = me.session.parent.as_deref().map(|parent_id| {
        list.sessions
            .iter()
            .find(|item| item.session.id == parent_id)
            .map_or(parent_id, |item| item.session.name.as_str())
    });
    let has_children = list
        .sessions
        .iter()
        .any(|item| item.session.parent.as_deref() == Some(session_id));
    let room = call_json::<_, _, RoomMeta>(host, SERVICE_ROOMS, "get_room", &list_req)
        .await
        .map(|meta| meta.name)
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| room_id.clone());
    Some(SessionFacts {
        role: match (parent, has_children) {
            (None, _) => Role::Root,
            (Some(_), true) => Role::Lead,
            (Some(_), false) => Role::Worker,
        },
        name: me.session.name.clone(),
        id: session_id.to_owned(),
        room,
        room_id,
        parent: parent.unwrap_or("owner").to_owned(),
        depth: me.depth,
    })
}
