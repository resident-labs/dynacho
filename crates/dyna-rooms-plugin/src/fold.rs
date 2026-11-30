use dyna_room::types::{Delivery, DeliveryState};

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::models::SessionRuntime;
use crate::store::{self, NS_SESS, Versioned, commit_batch, get_kv, put_op, sess_key};

const FOLD_BATCH: usize = 256;
const WRITE_AFTER: u64 = 64;

pub(crate) struct Standing {
    pub paused: bool,
    pub busy: bool,
}

pub(crate) async fn standing<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Standing, HostError> {
    let found = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id)).await?;
    Ok(found.map_or(
        Standing {
            paused: false,
            busy: false,
        },
        |v| Standing {
            paused: v.value.paused,
            busy: v.value.active_turn.is_some(),
        },
    ))
}

pub(crate) async fn load_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Versioned<SessionRuntime>, HostError> {
    let gate = state.gate(&sess_key(session_id));
    let _held = gate.hold().await;
    let Some(mut found) =
        get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id)).await?
    else {
        return Ok(Versioned {
            value: SessionRuntime::default(),
            version: 0,
        });
    };
    let start = found.value.watermark;
    let mut pushed = false;
    loop {
        let entries =
            store::read_feed(host, room_id, found.value.watermark, Some(FOLD_BATCH)).await?;
        let Some(last) = entries.last() else {
            break;
        };
        let last_seq = last.seq;
        for entry in &entries {
            for d in &entry.deliveries {
                if d.to.session_id() == Some(session_id) {
                    pushed = true;
                    found.value.open_deliveries.push(Delivery {
                        seq: entry.seq,
                        to: d.to.clone(),
                        surface: d.surface,
                        reply: d.reply.clone(),
                        wake: d.wake,
                        state: DeliveryState::Pending,
                        turn: None,
                        queue: None,
                        meant_for: d.meant_for.clone(),
                        why: d.why.clone(),
                        steered: false,
                    });
                }
            }
        }
        found.value.watermark = last_seq;
    }
    if pushed || found.value.watermark - start >= WRITE_AFTER {
        let op = put_op(NS_SESS, sess_key(session_id), &found.value, Some(found.version))?;
        let versions = commit_batch(host, vec![op]).await?;
        found.version = versions.first().copied().unwrap_or(found.version);
    }
    Ok(found)
}
