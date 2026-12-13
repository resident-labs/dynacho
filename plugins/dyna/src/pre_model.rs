use nacho_contracts::agent::{PreModelContinuation, PreModelMessage, PreModelPayload};

use crate::api::RoomsState;
use crate::claim::{Claim, claim_pending_steers};
use crate::fold::load_session;
use crate::host::{Host, HostError};
use crate::live_context::{render_live_context, turn_started};
use crate::models::{PreModelDelivery, RoomTree, SessionRuntime};
use crate::store::{get_meta, get_session_room, get_tree};

pub(crate) async fn on_pre_model_local<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    mut payload: PreModelPayload,
) -> Result<PreModelPayload, HostError> {
    let Some(room_id) = get_session_room(host, &payload.session_id).await? else {
        return Ok(payload);
    };
    let append = deliver(state, host, &room_id, &payload).await?;
    payload.messages.extend(append);
    Ok(payload)
}

async fn deliver<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    payload: &PreModelPayload,
) -> Result<Vec<PreModelMessage>, HostError> {
    let Some(tree) = get_tree(host, room_id).await? else {
        return Ok(Vec::new());
    };
    let mut rt = load_session(state, host, room_id, &payload.session_id).await?;
    if let Some(last) = &rt.value.pre_model_cache
        && last.answers(payload)
    {
        return Ok(last.replay());
    }
    let admitted = crate::handoff_state::read(host, &payload.session_id).await?;
    if let (Some(active), Some(turn)) = (&rt.value.active_turn, &admitted)
        && (turn.room_turn_id != active.turn_id || turn.loop_turn_id != payload.turn_id)
    {
        return Ok(Vec::new());
    }
    let before = serde_json::to_value(&rt.value).ok();
    let (mut append, mut posts, mut jobs) = (Vec::new(), Vec::new(), Vec::new());
    let offset = state.config.owner_utc_offset_minutes;
    if let Some(msg) = diff_live_context(host, &tree, &payload.session_id, &mut rt.value, offset).await? {
        append.push(msg);
    }
    let room_paused = get_meta(host, room_id).await?.is_some_and(|m| m.paused);
    if !room_paused
        && !rt.value.paused
        && let Some(active) = rt.value.active_turn.clone()
        && let Some(take_queued) = steer_take_queued(admitted.as_ref(), payload, &active)
    {
        let claim = Claim {
            room_id,
            viewer: &payload.session_id,
            tree: &tree,
            turn_id: &active.turn_id,
            steered: true,
            take_queued,
        };
        let claimed = claim_pending_steers(host, &mut rt.value, &claim, state.attachment_transfer.is_some()).await?;
        (posts, jobs) = (claimed.posts, claimed.jobs);
        append.extend(claimed.items.into_iter().map(steer_message));
    }
    if !append.is_empty() {
        rt.value.pre_model_cache = Some(PreModelDelivery {
            turn_id: payload.turn_id,
            step: payload.step,
            append: append.clone(),
            attachments_verified: true,
        });
    }
    if serde_json::to_value(&rt.value).ok() != before {
        rt.save(host).await?;
    }
    crate::job_release::release_claimed(host, room_id, &mut rt, &jobs).await;
    drop(rt);
    crate::activity::steered(host, &payload.session_id, posts).await;
    Ok(append)
}

fn steer_take_queued(
    admitted: Option<&crate::handoff_state::AdmittedTurn>,
    payload: &PreModelPayload,
    active: &crate::models::ActiveTurn,
) -> Option<bool> {
    let Some(admitted) = admitted else {
        return Some(true);
    };
    if admitted.room_turn_id != active.turn_id || admitted.loop_turn_id != payload.turn_id {
        return None;
    }
    if admitted.binding.runtime.is_some() {
        return (payload.step > 0).then_some(false);
    }
    Some(true)
}

fn steer_message(item: crate::models::SteerItem) -> PreModelMessage {
    PreModelMessage {
        continuation: Default::default(),
        content: item.prompt,
        images: item.images,
        attachments: item.attachments,
        visible: true,
        expire_on_compact: false,
    }
}

async fn diff_live_context<H: Host + ?Sized>(
    host: &H,
    room_tree: &RoomTree,
    session_id: &str,
    rt: &mut SessionRuntime,
    offset_minutes: i32,
) -> Result<Option<PreModelMessage>, HostError> {
    let started = rt
        .active_turn
        .as_ref()
        .map(|turn| turn_started(turn.started_at_ms, offset_minutes));
    let live = render_live_context(host, room_tree, session_id, started).await?;
    if live.is_empty() || live == rt.last_context {
        return Ok(None);
    }
    rt.last_context = live.clone();
    Ok(Some(PreModelMessage {
        continuation: PreModelContinuation::ContextOnly,
        content: live,
        images: Vec::new(),
        attachments: Vec::new(),
        visible: false,
        expire_on_compact: false,
    }))
}
