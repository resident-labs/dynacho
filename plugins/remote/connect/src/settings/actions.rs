use std::sync::Arc;

use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::Value;

use super::{
    ACTION_APPROVE, ACTION_CANCEL, ACTION_DENY, ACTION_KEEP, ACTION_REQUIRE_APPROVAL,
    ACTION_REVOKE_DEVICE, ACTION_REVOKE_DEVICE_ASK, ACTION_REVOKE_SESSION,
    ACTION_REVOKE_SESSION_ASK, ACTION_START, ACTION_UNLINK, ACTION_UNLINK_ASK, Confirm, Parts, Ui,
    UiState,
};
use crate::models::{
    ApproveDeviceReq, ConnectError, RevokeDeviceReq, SetSettingsReq, StartLinkReq,
};
use crate::store;

#[derive(Deserialize)]
struct Device {
    jkt: String,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
}

#[derive(Default, Deserialize)]
struct Toggle {
    #[serde(default)]
    checked: Option<bool>,
}

pub async fn handle_action(parts: &Parts, ui: &Ui, req: UiActionReq) -> UiActionRes {
    let mut state = ui.get();
    state.problem = None;
    state.notice = None;
    let result = apply(parts, &mut state, &req.action_id, req.payload).await;
    if let Err(message) = &result {
        state.problem = Some(message.clone());
    }
    ui.set(state);
    UiActionRes {
        ok: result.is_ok(),
        message: result.err(),
        data: Value::Null,
    }
}

async fn apply(
    parts: &Parts,
    state: &mut UiState,
    action_id: &str,
    payload: Value,
) -> Result<(), String> {
    match action_id {
        ACTION_START | ACTION_CANCEL | ACTION_UNLINK_ASK | ACTION_UNLINK | ACTION_KEEP => {
            link_action(parts, state, action_id).await
        }
        ACTION_REQUIRE_APPROVAL => {
            require_approval(parts, serde_json::from_value(payload).unwrap_or_default()).await
        }
        ACTION_APPROVE | ACTION_DENY => decide(parts, state, action_id, parse(payload)?).await,
        ACTION_REVOKE_DEVICE_ASK => {
            let device: Device = parse(payload)?;
            state.confirm = Some(Confirm::Device(device.jkt));
            Ok(())
        }
        ACTION_REVOKE_DEVICE => revoke_device(parts, state, parse(payload)?).await,
        ACTION_REVOKE_SESSION_ASK => {
            let session: Session = parse(payload)?;
            state.confirm = Some(Confirm::Session(session.session_id));
            Ok(())
        }
        ACTION_REVOKE_SESSION => revoke_session(parts, state, parse(payload)?).await,
        other => Err(format!("dyna.connect has no action {other}")),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, String> {
    serde_json::from_value(payload).map_err(|error| format!("bad action payload: {error}"))
}

fn failed(what: &str, error: &ConnectError) -> String {
    let reason = error.to_string();
    let mut chars = reason.trim().chars();
    let reason: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return format!("{what}."),
    };
    if reason.ends_with(['.', '!', '?']) {
        format!("{what}. {reason}")
    } else {
        format!("{what}. {reason}.")
    }
}

async fn link_action(parts: &Parts, state: &mut UiState, action_id: &str) -> Result<(), String> {
    let host = parts.host.as_ref();
    let asked = state.confirm.take();
    match action_id {
        ACTION_START => parts
            .ops
            .start_link(
                Arc::clone(&parts.host),
                StartLinkReq {
                    relay: parts.relay.clone(),
                    ..StartLinkReq::default()
                },
            )
            .await
            .map(|_| ())
            .map_err(|error| failed("Connect did not turn on", &error)),
        ACTION_CANCEL => parts
            .ops
            .cancel_link(host)
            .await
            .map_err(|error| failed("The link was not canceled", &error)),
        ACTION_UNLINK_ASK => {
            state.confirm = Some(Confirm::Unlink);
            Ok(())
        }
        ACTION_UNLINK if asked == Some(Confirm::Unlink) => {
            parts
                .ops
                .unlink(host)
                .await
                .map_err(|error| failed("Connect did not turn off", &error))?;
            state.notice = Some("Connect is off. Its sign-ins ended.".to_owned());
            Ok(())
        }
        ACTION_UNLINK => Err("Choose Turn off Connect first, then confirm.".to_owned()),
        _ => Ok(()),
    }
}

async fn require_approval(parts: &Parts, toggle: Toggle) -> Result<(), String> {
    let host = parts.host.as_ref();
    let checked = match toggle.checked {
        Some(checked) => checked,
        None => {
            !store::get_settings(host)
                .await
                .map_err(|error| failed("The setting did not change", &error))?
                .require_device_approval
        }
    };
    let req = SetSettingsReq {
        require_device_approval: Some(checked),
        ..SetSettingsReq::default()
    };
    parts
        .sessions
        .set_settings(host, req)
        .await
        .map(|_| ())
        .map_err(|error| failed("The setting did not change", &error))
}

async fn decide(
    parts: &Parts,
    state: &mut UiState,
    action_id: &str,
    device: Device,
) -> Result<(), String> {
    let host = parts.host.as_ref();
    if action_id == ACTION_DENY {
        parts
            .sessions
            .deny_device(host, &device.jkt)
            .await
            .map_err(|error| failed("The request was not denied", &error))?;
        state.notice = Some("Denied. That browser was not signed in.".to_owned());
        return Ok(());
    }
    let req = ApproveDeviceReq {
        jkt: device.jkt,
        label: None,
    };
    let trusted = parts
        .sessions
        .approve_device(host, req)
        .await
        .map_err(|error| failed("The device was not approved", &error))?;
    state.notice = Some(format!(
        "Approved {}. It signs in by itself.",
        trusted.verification_code
    ));
    Ok(())
}

async fn revoke_device(parts: &Parts, state: &mut UiState, device: Device) -> Result<(), String> {
    if state.confirm.take() != Some(Confirm::Device(device.jkt.clone())) {
        return Err("Choose Revoke first, then confirm.".to_owned());
    }
    parts
        .sessions
        .revoke_device(parts.host.as_ref(), RevokeDeviceReq { jkt: device.jkt })
        .await
        .map_err(|error| failed("The device was not revoked", &error))?;
    state.notice = Some("Revoked. Its sign-ins ended.".to_owned());
    Ok(())
}

async fn revoke_session(
    parts: &Parts,
    state: &mut UiState,
    session: Session,
) -> Result<(), String> {
    if state.confirm.take() != Some(Confirm::Session(session.session_id.clone())) {
        return Err("Choose Revoke first, then confirm.".to_owned());
    }
    parts
        .sessions
        .revoke_session(parts.host.as_ref(), &session.session_id)
        .await
        .map_err(|error| failed("The sign-in was not revoked", &error))?;
    state.notice = Some("Revoked. That browser is signed out.".to_owned());
    Ok(())
}
