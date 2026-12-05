use dyna_room::types::SessionState;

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
