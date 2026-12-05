use dyna_room::types::SessionState;
use serde_json::Value;

use crate::host::Host;
use crate::store;

pub(crate) async fn is_closed_room_session<H: Host + ?Sized>(host: &H, session_id: &str) -> bool {
    let Ok(Some(room_id)) = store::get_session_room(host, session_id).await else {
        return false;
    };
    let Ok(Some(tree)) = store::get_stored_tree(host, &room_id).await else {
        return false;
    };
    tree.sessions
        .get(session_id)
        .is_some_and(|sess| sess.state == SessionState::Closed)
}

pub(crate) async fn cancel_starting_turn<H: Host + ?Sized>(host: &H, payload: &Value) {
    if !turn_starting(payload) {
        return;
    }
    let Some(session_id) = payload.get("session_id").and_then(Value::as_str) else {
        return;
    };
    if is_closed_room_session(host, session_id).await {
        crate::ops_sessions::cancel_closed_turns(host, &[session_id.to_owned()]).await;
    }
}

fn turn_starting(payload: &Value) -> bool {
    matches!(
        payload
            .get("phase")
            .and_then(|phase| phase.get("phase"))
            .and_then(Value::as_str),
        Some("pending_model" | "pending_exec")
    )
}
