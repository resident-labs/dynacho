use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode};
use crate::interrupt::{self, InterruptReq, InterruptRes};
use crate::link::LinkEnvelope;
use crate::ops::{self, PostNoticeReq};
use crate::store::{self, NS_INDEX};

#[derive(Debug, Deserialize)]
struct LinkWakeReq {
    job_id: String,
    text: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct LinkWakeRes {
    pub woken: bool,
    pub duplicate: bool,
}

pub(crate) async fn link_interrupt<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<InterruptRes, HostError> {
    interrupt::interrupt_pending(
        host,
        InterruptReq {
            session_id: env.session_id,
        },
    )
    .await
}

pub(crate) async fn link_wake<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    env: LinkEnvelope,
) -> Result<LinkWakeRes, HostError> {
    let req: LinkWakeReq = decode(env.payload)?;
    let job_id = req.job_id.trim();
    if job_id.is_empty() || req.text.trim().is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "job_id and text are required",
        ));
    }
    let key = format!("job_wake:{}:{job_id}", env.session_id);
    let _guard = state
        .gate(&format!("job_wake:{}", env.session_id))
        .hold_owned()
        .await;
    let existing = store::get_kv::<H, Value>(host, NS_INDEX, &key).await?;
    if matches!(existing, Some(value) if !value.is_null()) {
        return Ok(LinkWakeRes {
            woken: false,
            duplicate: true,
        });
    }
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id: env.room_id,
            target_session_id: Some(env.session_id),
            text: req.text,
            notice_kind: None,
            client_id: None,
            immediate: true,
        },
    )
    .await?;
    store::put_kv(host, NS_INDEX, &key, &true).await?;
    Ok(LinkWakeRes {
        woken: true,
        duplicate: false,
    })
}
