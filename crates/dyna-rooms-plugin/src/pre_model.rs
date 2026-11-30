use nacho_contracts::agent::{PreModelMessage, PreModelPayload, PreModelPhase};

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::models::{BridgePreModelRes, PreModelDelivery, RoomTree, SessionRuntime};
use crate::store::{
    MAX_CAS_ATTEMPTS, NS_SESS, cas_exhausted, commit_batch, get_sess, get_session_room, get_tree,
    is_cas_conflict, put_op, sess_key,
};
use crate::wake::{claim_pending_steers, render_live_context};

pub(crate) async fn on_pre_model_local<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    mut payload: PreModelPayload,
) -> Result<PreModelPayload, HostError> {
    if payload.phase != PreModelPhase::BeforeStep {
        return Ok(payload);
    }
    let Some(room_id) = get_session_room(host, &payload.session_id).await? else {
        return Ok(payload);
    };
    let append = deliver(host, &room_id, &payload, false).await?;
    payload.append.extend(append);
    Ok(payload)
}

pub(crate) async fn on_pre_model_bridge<H: Host + ?Sized>(
    _state: &RoomsState,
    host: &H,
    payload: PreModelPayload,
) -> Result<BridgePreModelRes, HostError> {
    let Some(room_id) = get_session_room(host, &payload.session_id).await? else {
        return Ok(BridgePreModelRes { append: Vec::new() });
    };
    let append = deliver(host, &room_id, &payload, true).await?;
    Ok(BridgePreModelRes { append })
}

async fn deliver<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    payload: &PreModelPayload,
    claim_steers: bool,
) -> Result<Vec<PreModelMessage>, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_deliver(host, room_id, payload, claim_steers).await {
            Ok(append) => return Ok(append),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("on_pre_model"))
}

async fn try_deliver<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    payload: &PreModelPayload,
    claim_steers: bool,
) -> Result<Vec<PreModelMessage>, HostError> {
    let Some(tree_v) = get_tree(host, room_id).await? else {
        return Ok(Vec::new());
    };
    let mut rt_v = get_sess(host, &payload.session_id).await?;
    if let Some(last) = &rt_v.value.last_pre_model
        && last.answers(payload)
    {
        return Ok(last.append.clone());
    }
    let before = serde_json::to_value(&rt_v.value).ok();
    let mut append = Vec::new();
    if payload.phase == PreModelPhase::BeforeStep
        && let Some(msg) =
            diff_live_context(host, &tree_v.value, &payload.session_id, &mut rt_v.value).await?
    {
        append.push(msg);
    }
    if claim_steers && let Some(active) = rt_v.value.active_turn.clone() {
        let steers = claim_pending_steers(host, room_id, &mut rt_v.value, &active.turn_id, false).await?;
        append.extend(steers.into_iter().map(|item| PreModelMessage {
            content: item.prompt,
            images: item.images,
            visible: true,
        }));
    }
    if !append.is_empty() {
        rt_v.value.last_pre_model = Some(PreModelDelivery {
            turn_id: payload.turn_id,
            step: payload.step,
            phase: payload.phase,
            append: append.clone(),
        });
    }
    if serde_json::to_value(&rt_v.value).ok() != before {
        let op = put_op(
            NS_SESS,
            sess_key(&payload.session_id),
            &rt_v.value,
            Some(rt_v.version),
        )?;
        commit_batch(host, vec![op]).await?;
    }
    Ok(append)
}

async fn diff_live_context<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    session_id: &str,
    rt: &mut SessionRuntime,
) -> Result<Option<PreModelMessage>, HostError> {
    let live = render_live_context(host, room_tree, session_id).await?;
    if live.is_empty() || live == rt.last_context {
        return Ok(None);
    }
    rt.last_context = live.clone();
    Ok(Some(PreModelMessage {
        content: live,
        images: Vec::new(),
        visible: false,
    }))
}
