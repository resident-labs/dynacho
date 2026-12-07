use dyna_room::types::{Delivery, DeliveryState, DeliveryTiming};
use tokio::sync::OwnedMutexGuard;

use crate::api::RoomsState;
use crate::host::{Host, HostError};
use crate::models::SessionRuntime;
use crate::store::{self, NS_SESS, get_kv, put_kv, sess_key};

const FOLD_BATCH: usize = 256;
const WRITE_AFTER: u64 = 64;

pub(crate) struct Session {
    pub value: SessionRuntime,
    id: String,
    _held: OwnedMutexGuard<()>,
}

impl Session {
    pub(crate) async fn save<H: Host + ?Sized>(&self, host: &H) -> Result<(), HostError> {
        put_kv(host, NS_SESS, &sess_key(&self.id), &self.value).await
    }
}

pub(crate) struct Standing {
    pub paused: bool,
    pub busy: bool,
    pub deferred: Option<crate::availability::AvailabilityWait>,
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
            deferred: None,
        },
        |rt| Standing {
            paused: rt.paused,
            busy: rt.active_turn.is_some(),
            deferred: rt.availability_wait,
        },
    ))
}

pub(crate) async fn load_stored_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
) -> Result<(Session, bool), HostError> {
    let held = state.gate(&sess_key(session_id)).hold_owned().await;
    let value = get_kv::<H, SessionRuntime>(host, NS_SESS, &sess_key(session_id)).await?;
    let missing = value.is_none();
    let found = Session {
        value: value.unwrap_or_default(),
        id: session_id.to_owned(),
        _held: held,
    };
    Ok((found, missing))
}

pub(crate) async fn load_session<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Session, HostError> {
    let (mut found, missing) = load_stored_session(state, host, session_id).await?;
    if missing {
        return Ok(found);
    }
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
                        timing: DeliveryTiming::from_immediate(d.immediate),
                        state: DeliveryState::Pending,
                        turn: None,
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
        found.save(host).await?;
    }
    Ok(found)
}
