use dyna_room::types::SessionState;
use dyna_session_contracts::PromptUpdated;
use serde::Deserialize;
use serde_json::Value;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::ops::{PostNoticeReq, post_notice_with_wake};
use crate::store::{get_session_room, get_stored_tree};

#[derive(Debug, Deserialize)]
struct PostCompactEvent {
    session_id: String,
}

pub(crate) async fn on_post_compact<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let event: PostCompactEvent = serde_json::from_value(data)
        .map_err(|err| HostError::new("invalid_event", err.to_string()))?;
    post_session_notice(state, host, &event.session_id, "compacted its context.").await
}

pub(crate) async fn on_prompt_updated<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let event: PromptUpdated = serde_json::from_value(data)
        .map_err(|err| HostError::new("invalid_event", err.to_string()))?;
    post_session_notice(state, host, &event.session_id, "received a prompt update.").await
}

async fn post_session_notice<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
    line: &str,
) -> Result<(), HostError> {
    let Some(room_id) = get_session_room(host, session_id).await? else {
        return Ok(());
    };
    let Some(tree) = get_stored_tree(host, &room_id).await? else {
        return Ok(());
    };
    let Some(session) = tree
        .sessions
        .get(session_id)
        .filter(|session| session.state == SessionState::Open)
    else {
        return Ok(());
    };
    let name = session
        .name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    post_notice_with_wake(
        state,
        host,
        PostNoticeReq {
            room_id,
            target_session_id: None,
            text: format!("{name} {line}"),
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
