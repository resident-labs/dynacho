use dyna_room::api::{FeedEntry, RoomTree};
use dyna_room::types::Principal;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError};
use crate::models::SessionRuntime;
use crate::ops::load_tree;
use crate::pending::pending_entries;
use crate::store::{NS_SESS, get_kv, get_session_room, sess_key};

#[derive(Debug, Deserialize)]
pub(crate) struct InterruptReq {
    pub session_id: String,
    #[serde(default)]
    pub since_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Sender {
    pub kind: &'static str,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct InterruptRes {
    pub from: Option<Sender>,
}

fn sender_of(room: &RoomTree, session_id: &str, entry: &FeedEntry) -> Option<Sender> {
    let tree = room.tree();
    let named = |id: &str, kind| Sender {
        kind,
        name: room
            .sessions
            .get(id)
            .map_or_else(|| id.to_owned(), |s| s.name.clone()),
    };
    match &entry.from {
        Principal::Owner => Some(Sender {
            kind: "owner",
            name: "owner".to_owned(),
        }),
        Principal::Session { session } if tree.parent(session_id) == Some(session.as_str()) => {
            Some(named(session, "parent"))
        }
        Principal::Session { session } if tree.above(session, session_id) => {
            Some(named(session, "above"))
        }
        _ => None,
    }
}

pub(crate) async fn interrupt_pending<H: Host + ?Sized>(
    host: &H,
    req: InterruptReq,
) -> Result<InterruptRes, HostError> {
    let session_id = req.session_id.as_str();
    let Some(room_id) = get_session_room(host, session_id).await? else {
        return Ok(InterruptRes { from: None });
    };
    let entries = pending_entries(host, &room_id, session_id, true).await?;
    let room = load_tree(host, &room_id).await?;
    let active = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id))
        .await?
        .and_then(|rt| rt.active_turn);
    let external =
        crate::handoff_state::externally_driven(host, session_id, active.as_ref()).await?;
    let since = if external { req.since_ms } else { None };
    let from = entries
        .iter()
        .filter(|e| since.is_none_or(|since| e.created_at_ms >= since))
        .find_map(|e| sender_of(&room, session_id, e));
    Ok(InterruptRes { from })
}
