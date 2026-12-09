use dyna_machines_contracts::{BoxLifecycle, BoxLifecycleEvent};
use dyna_room::types::SessionState;
use serde_json::Value;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::ops::{PostNoticeReq, post_notice_with_wake};
use crate::store::{get_session_room, get_stored_tree};

pub(crate) async fn on_box_lifecycle<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let event: BoxLifecycleEvent = serde_json::from_value(data)
        .map_err(|err| HostError::new("invalid_event", err.to_string()))?;
    let Some(room_id) = get_session_room(host, &event.session_id).await? else {
        return Ok(());
    };
    let Some(tree) = get_stored_tree(host, &room_id).await? else {
        return Ok(());
    };
    let Some(session) = tree
        .sessions
        .get(&event.session_id)
        .filter(|session| session.state == SessionState::Open)
    else {
        return Ok(());
    };
    let name = session
        .name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let verb = match event.change {
        BoxLifecycle::Started => "started",
        BoxLifecycle::Stopped => "stopped",
    };
    post_notice_with_wake(
        state,
        host,
        PostNoticeReq {
            room_id,
            target_session_id: None,
            text: format!("{name} box {verb}."),
            notice_kind: None,
            client_id: None,
            immediate: false,
            attachments: Vec::new(),
        },
        false,
    )
    .await?;
    Ok(())
}
