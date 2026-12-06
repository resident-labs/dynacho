use dyna_session_contracts::{
    AcpToolAdmission, AcpToolSelection, CodemodeAdmission, TOPIC_CODEMODE_ADMISSION,
};

use crate::account_switch::{FreshSwitchRecord, fresh_key};
use crate::api::RoomsState;
use crate::handoff_state::{self, Delivery};
use crate::host::{Host, HostError, decode, encode};
use crate::models::SessionRuntime;
use crate::store::{NS_SESS, get_kv, get_session_room, sess_key};

pub(crate) async fn select<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    requested: bool,
) -> Result<Option<String>, HostError> {
    if !requested {
        return Ok(None);
    }
    let admission = CodemodeAdmission {
        session_id: session_id.to_owned(),
        direct_tool: None,
    };
    let result = host
        .emit_intercept(TOPIC_CODEMODE_ADMISSION, encode(&admission)?)
        .await?;
    let declared = decode::<CodemodeAdmission>(result)?;
    let tool = declared
        .direct_tool
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if declared.session_id != session_id || tool.is_none() {
        return Err(HostError::new(
            "narrow_acp_unavailable",
            "This profile requires codemode-only ACP mode, but no working boxed tool bridge is available for this session.",
        ));
    }
    Ok(tool)
}

pub(crate) async fn read<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: &AcpToolAdmission,
) -> Result<AcpToolSelection, HostError> {
    let sid = &req.session_id;
    let key = sess_key(sid);
    let _held = state.gate(&key).hold_owned().await;
    let runtime = get_kv::<H, SessionRuntime>(host, NS_SESS, &key).await?;
    let admitted = handoff_state::read(host, sid).await?;
    if get_session_room(host, sid).await?.is_none() {
        if runtime.is_none()
            && admitted.is_none()
            && get_kv::<H, FreshSwitchRecord>(host, NS_SESS, &fresh_key(sid))
                .await?
                .is_none()
        {
            return Ok(AcpToolSelection::Unmanaged);
        }
    } else if let (Some(active), Some(turn)) = (runtime.and_then(|rt| rt.active_turn), admitted)
        && turn.room_turn_id == active.turn_id
        && turn.loop_turn_id == req.loop_turn_id
        && turn.route_provider == req.route_provider
        && turn.route_model == req.route_model
        && turn.binding.runtime.is_some()
        && req.account_id.as_deref() == Some(turn.binding.account.as_str())
        && !turn.binding.account.is_empty()
        && turn.binding.account.trim() == turn.binding.account
        && turn.delivery == Delivery::Pending
    {
        return Ok(AcpToolSelection::Admitted {
            direct_tool: turn.acp_direct_tool,
        });
    }
    Err(HostError::new(
        "acp_admission_mismatch",
        "The CLI turn does not match a pending Rooms admission.",
    ))
}
