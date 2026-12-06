use std::collections::BTreeMap;

use dyna_machines_contracts::{
    EnrollMachineReq, MachineState, ProbeMachineReq, RemoveMachineReq, SetMachineStateReq,
    SshProfile,
};
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::Value;

use crate::native::DynaMachinesNativePlugin;

use super::{
    ACTION_ENROLL_CANCEL, ACTION_ENROLL_OPEN, ACTION_ENROLL_SUBMIT, ACTION_PROBE, ACTION_REMOVE,
    ACTION_REMOVE_ASK, ACTION_REMOVE_KEEP, ACTION_SET_STATE, SettingsUi, field_id, outcome,
};

#[derive(Deserialize)]
struct MachineIdPayload {
    enrollment_id: String,
}

#[derive(Deserialize)]
struct SetStatePayload {
    enrollment_id: String,
    state: MachineState,
}

#[derive(Default, Deserialize)]
struct EnrollSubmitPayload {
    #[serde(default)]
    fields: BTreeMap<String, String>,
}

pub(crate) async fn handle(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    req: UiActionReq,
) -> UiActionRes {
    let result = apply(plugin, ui, &req.action_id, req.payload).await;
    match result {
        Ok(notice) => {
            ui.update(|state| {
                state.error = None;
                state.notice = notice;
            });
            plugin.emit_ui_updated().await;
            outcome(true, None)
        }
        Err(message) => {
            ui.update(|state| {
                state.error = Some(message.clone());
                state.notice = None;
            });
            plugin.emit_ui_updated().await;
            outcome(false, Some(message))
        }
    }
}

async fn apply(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    action_id: &str,
    payload: Value,
) -> Result<Option<String>, String> {
    match action_id {
        ACTION_PROBE => probe(plugin, payload).await,
        ACTION_SET_STATE => set_state(plugin, payload).await,
        ACTION_REMOVE_ASK => remove_ask(ui, payload),
        ACTION_REMOVE_KEEP => {
            ui.update(|s| s.removing_id = None);
            Ok(None)
        }
        ACTION_REMOVE => remove_confirmed(plugin, ui, payload).await,
        ACTION_ENROLL_OPEN => enroll_toggle(ui),
        ACTION_ENROLL_CANCEL => {
            ui.update(|s| s.enrolling = false);
            Ok(None)
        }
        ACTION_ENROLL_SUBMIT => enroll_submit(plugin, ui, payload).await,
        other => Err(format!("unsupported action {other}")),
    }
}

async fn probe(plugin: &DynaMachinesNativePlugin, payload: Value) -> Result<Option<String>, String> {
    let req: MachineIdPayload = parse(payload)?;
    let res = plugin
        .probe(ProbeMachineReq {
            enrollment_id: req.enrollment_id,
        })
        .await
        .map_err(|err| err.to_string())?;
    if res.probe.reachable {
        Ok(Some("Machine probe succeeded.".to_owned()))
    } else {
        let detail = res
            .probe
            .detail
            .unwrap_or_else(|| "machine unreachable".to_owned());
        Ok(Some(format!("Probe unreachable: {detail}")))
    }
}

async fn set_state(
    plugin: &DynaMachinesNativePlugin,
    payload: Value,
) -> Result<Option<String>, String> {
    let req: SetStatePayload = parse(payload)?;
    plugin
        .set_state(SetMachineStateReq {
            enrollment_id: req.enrollment_id,
            state: req.state,
        })
        .await
        .map_err(|err| err.to_string())?;
    Ok(None)
}

fn remove_ask(ui: &SettingsUi, payload: Value) -> Result<Option<String>, String> {
    let req: MachineIdPayload = parse(payload)?;
    ui.update(|s| {
        s.removing_id = Some(req.enrollment_id);
        s.enrolling = false;
    });
    Ok(None)
}

async fn remove_confirmed(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    payload: Value,
) -> Result<Option<String>, String> {
    let req: MachineIdPayload = parse(payload)?;
    let mut matched = false;
    ui.update(|s| {
        if s.removing_id.as_deref() == Some(req.enrollment_id.as_str()) {
            s.removing_id = None;
            matched = true;
        }
    });
    if !matched {
        return Err("Remove confirmation is stale; select Remove again.".to_owned());
    }
    plugin
        .remove(RemoveMachineReq {
            enrollment_id: req.enrollment_id,
        })
        .await
        .map_err(|err| err.to_string())?;
    Ok(Some("Machine removed.".to_owned()))
}

fn enroll_toggle(ui: &SettingsUi) -> Result<Option<String>, String> {
    ui.update(|s| {
        if s.enrolling {
            s.enrolling = false;
        } else {
            s.generation = s.generation.wrapping_add(1);
            s.enrolling = true;
            s.removing_id = None;
        }
    });
    Ok(None)
}

async fn enroll_submit(
    plugin: &DynaMachinesNativePlugin,
    ui: &SettingsUi,
    payload: Value,
) -> Result<Option<String>, String> {
    let state = ui.get();
    if !state.enrolling {
        return Err("Open the enroll form first.".to_owned());
    }
    let req: EnrollSubmitPayload = parse(payload).unwrap_or_default();
    let generation = state.generation;
    let port = parse_port(read_field(&req.fields, generation, "port"))?;
    let enroll_req = EnrollMachineReq {
        slug: read_field(&req.fields, generation, "slug").unwrap_or_default(),
        label: read_field(&req.fields, generation, "label").unwrap_or_default(),
        state: Some(MachineState::Active),
        exec_ssh: SshProfile {
            destination: read_field(&req.fields, generation, "destination").unwrap_or_default(),
            port,
            user: read_field(&req.fields, generation, "user").unwrap_or_default(),
            identity_file: read_field(&req.fields, generation, "identity_file").unwrap_or_default(),
            host_key: read_field(&req.fields, generation, "host_key").unwrap_or_default(),
        },
    };
    let res = plugin
        .enroll(enroll_req)
        .await
        .map_err(|err| err.to_string())?;
    ui.update(|s| s.enrolling = false);
    Ok(Some(format!("Enrolled {}.", res.record.label)))
}

fn parse_port(raw: Option<String>) -> Result<u16, String> {
    let Some(text) = raw else {
        return Ok(22);
    };
    let port = text
        .parse::<u16>()
        .map_err(|_| "Port must be a number between 1 and 65535.".to_owned())?;
    if port == 0 {
        return Err("Port must be between 1 and 65535.".to_owned());
    }
    Ok(port)
}

fn read_field(fields: &BTreeMap<String, String>, generation: u64, name: &str) -> Option<String> {
    fields
        .get(&field_id(generation, name))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, String> {
    serde_json::from_value(payload).map_err(|error| format!("bad action payload: {error}"))
}
