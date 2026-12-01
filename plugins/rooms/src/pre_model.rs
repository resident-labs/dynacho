use dyna_room::types::DeliveryState;
use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use serde::Deserialize;
use serde_json::Value;

use crate::api::RoomsState;
use crate::claim::{Claim, claim_pending_steers};
use crate::fold::load_session;
use crate::host::{Host, HostError, decode};
use crate::live_context::{render_live_context, turn_started};
use crate::models::{PreModelDelivery, RoomTree, SessionRuntime, box_runtime};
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
    if let Some(last) = &rt.value.last_pre_model
        && last.answers(payload)
    {
        return Ok(last.append.clone());
    }
    let before = serde_json::to_value(&rt.value).ok();
    let mut append = Vec::new();
    let offset = state.config.owner_utc_offset_minutes;
    if let Some(msg) =
        diff_live_context(host, &tree, &payload.session_id, &mut rt.value, offset).await?
    {
        append.push(msg);
    }
    let room_paused = get_meta(host, room_id).await?.is_some_and(|m| m.paused);
    if !room_paused
        && !rt.value.paused
        && let Some(active) = rt.value.active_turn.clone()
    {
        let runs_in_box = tree.sessions.get(&payload.session_id).is_some_and(|sess| {
            box_runtime(state.config.remote_runtime.as_deref(), &sess.host).is_some()
        });
        let claim = Claim {
            room_id,
            viewer: &payload.session_id,
            tree: &tree,
            turn_id: &active.turn_id,
            steered: true,
            sent_at: runs_in_box.then_some((payload.turn_id, payload.step)),
        };
        let steers = claim_pending_steers(host, &mut rt.value, &claim).await?;
        let prepared = prepare_steer_messages(host, &payload.session_id, steers).await;
        append.extend(prepared);
    }
    if !append.is_empty() {
        rt.value.last_pre_model = Some(PreModelDelivery {
            turn_id: payload.turn_id,
            step: payload.step,
            append: append.clone(),
        });
    }
    if serde_json::to_value(&rt.value).ok() != before {
        rt.save(host).await?;
    }
    Ok(append)
}

#[derive(Deserialize)]
struct PreModelApplied {
    session_id: String,
    turn_id: u64,
    step: u32,
}

pub(crate) async fn on_applied<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    data: Value,
) -> Result<(), HostError> {
    let applied: PreModelApplied = decode(data)?;
    let Some(room_id) = get_session_room(host, &applied.session_id).await? else {
        return Ok(());
    };
    let mut rt = load_session(state, host, &room_id, &applied.session_id).await?;
    let mut changed = false;
    let active = rt.value.active_turn.as_ref().map(|turn| turn.turn_id.clone());
    for delivery in &mut rt.value.open_deliveries {
        if let DeliveryState::Sent { turn_id, step } = delivery.state
            && (turn_id, step) <= (applied.turn_id, applied.step)
        {
            delivery.state = if delivery.turn == active {
                DeliveryState::Taken
            } else {
                DeliveryState::Read
            };
            changed = true;
        }
    }
    if changed {
        rt.save(host).await?;
    }
    Ok(())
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
        content: live,
        images: Vec::new(),
        visible: false,
    }))
}

async fn prepare_steer_messages<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    steers: Vec<crate::models::SteerItem>,
) -> Vec<PreModelMessage> {
    let has_att = steers.iter().any(|item| !item.attachments.is_empty());
    let supports_vision = if has_att {
        crate::profile::turn_model(host, session_id)
            .await
            .is_ok_and(|m| m.supports_vision.unwrap_or(false))
    } else {
        false
    };
    let mut out = Vec::with_capacity(steers.len());
    for mut item in steers {
        if !item.attachments.is_empty() {
            let (suffix, images) = crate::attachments::prepare_turn(
                host,
                session_id,
                &item.attachments,
                supports_vision,
            )
            .await;
            item.prompt = crate::attachments::append_prompt_suffix(item.prompt, &suffix);
            item.images.extend(images);
        }
        out.push(PreModelMessage {
            content: item.prompt,
            images: item.images,
            visible: true,
        });
    }
    out
}
