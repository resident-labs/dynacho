use std::collections::BTreeSet;

use dyna_machines_contracts::{ListMachinesRes, METHOD_LIST, MachineRecord, MachineState};
use dyna_ui_nodes::{self as nodes, field_group};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiActionReq, UiActionRes,
    UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::manifest::{ID, MACHINES_SERVICE, SERVICE, UI_SHELL_SERVICE};
use crate::models::SetRoomEligibilityReq;
use crate::native::DynaMachineToolsNativePlugin;
use crate::store;

pub(crate) const SLOT_ROOM_SETTINGS: &str = "room_settings";
pub(crate) const PROVIDER_ID: &str = "dyna.machine-tools.room-settings";
pub(crate) const ACTION_SET_ROOM_ELIGIBILITY: &str = "machine_tools.set_room_eligibility";

const MACHINES_HELPER: &str =
    "Enrolled machines this room may target with hostexec. Commands still require approval.";

#[derive(Deserialize)]
struct RenderUiReq {
    #[serde(default)]
    slot: String,
    #[serde(default)]
    room_id: String,
}

#[derive(Deserialize)]
struct SetEligibilityPayload {
    room_id: String,
    enrollment_id: String,
    checked: bool,
}

pub(crate) async fn register(ctx: &Context) {
    let req = json!({
        "id": PROVIDER_ID,
        "plugin_id": ID,
        "service": SERVICE,
        "slot": SLOT_ROOM_SETTINGS,
        "priority": 10,
    });
    if let Ok(payload) = Payload::json(&req) {
        let _ = ctx
            .call_service(UI_SHELL_SERVICE, "register_slot_provider", payload)
            .await;
    }
}

pub(crate) async fn unregister(ctx: &Context) {
    if let Ok(payload) = Payload::json(&json!({ "plugin_id": ID })) {
        let _ = ctx
            .call_service(UI_SHELL_SERVICE, "unregister_plugin", payload)
            .await;
    }
}

pub(crate) async fn render_surface(
    ctx: &Context,
    input: Payload,
) -> Result<UiSurface, KernelError> {
    let req: RenderUiReq = if input.body.is_empty() {
        RenderUiReq {
            slot: SLOT_ROOM_SETTINGS.to_owned(),
            room_id: String::new(),
        }
    } else {
        input.parse_json()?
    };
    if !req.slot.is_empty() && req.slot != SLOT_ROOM_SETTINGS {
        return Err(KernelError::plugin(
            "unknown_slot",
            format!("unsupported slot '{}'", req.slot),
        ));
    }
    let root = render_section(ctx, req.room_id.trim()).await;
    Ok(UiSurface {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    })
}

async fn render_section(ctx: &Context, room_id: &str) -> UiNode {
    let mut children = vec![nodes::text(MACHINES_HELPER, TextSize::Xs, UiTone::Muted)];
    match load_machines_and_eligibility(ctx, room_id).await {
        Ok((machines, _)) if machines.is_empty() => children.push(nodes::text(
            "No machines enrolled yet.",
            TextSize::Xs,
            UiTone::Muted,
        )),
        Ok((machines, eligible)) => children.push(machine_list(room_id, &machines, &eligible)),
        Err(err) => children.push(nodes::text(
            format!("Couldn't load machines: {err}"),
            TextSize::Xs,
            UiTone::Danger,
        )),
    }
    field_group("Machines", None, nodes::column(8, children), None)
}

async fn load_machines_and_eligibility(
    ctx: &Context,
    room_id: &str,
) -> Result<(Vec<MachineRecord>, BTreeSet<String>), KernelError> {
    let listed: ListMachinesRes = ctx
        .call_service(MACHINES_SERVICE, METHOD_LIST, Payload::empty())
        .await?
        .parse_json()?;
    let machines: Vec<MachineRecord> = listed.machines.into_iter().map(|v| v.record).collect();
    if machines.is_empty() || room_id.is_empty() {
        return Ok((machines, BTreeSet::new()));
    }
    let eligible = store::list_eligible(ctx, room_id)
        .await?
        .into_iter()
        .collect();
    Ok((machines, eligible))
}

fn machine_list(room_id: &str, machines: &[MachineRecord], eligible: &BTreeSet<String>) -> UiNode {
    let mut rows = Vec::new();
    for (idx, machine) in machines.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        let is_eligible = eligible.contains(&machine.enrollment_id);
        rows.push(machine_row(room_id, machine, is_eligible));
    }
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            ..NodeStyle::default()
        },
        rows,
    )
}

fn machine_row(room_id: &str, machine: &MachineRecord, eligible: bool) -> UiNode {
    let mut title_row = vec![nodes::bold(
        machine.label.as_str(),
        TextSize::Sm,
        UiTone::Default,
    )];
    if let Some((badge_label, tone)) = state_badge(machine.state) {
        title_row.push(nodes::badge(badge_label, tone));
    }
    let subtitle = format!(
        "{} · {}@{}:{}",
        machine.slug, machine.exec_ssh.user, machine.exec_ssh.destination, machine.exec_ssh.port
    );
    let copy = nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(2),
            flex_grow: Some(1),
            ..NodeStyle::default()
        },
        vec![
            nodes::row(8, title_row),
            nodes::text(subtitle, TextSize::Xs, UiTone::Muted),
        ],
    );
    let toggle = UiNode::ToggleSwitch {
        id: format!(
            "dyna.machine-tools.room-machine.{room_id}.{}",
            machine.enrollment_id
        ),
        label: None,
        checked: eligible,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_SET_ROOM_ELIGIBILITY.to_owned(),
        payload: json!({
            "room_id": room_id,
            "enrollment_id": machine.enrollment_id,
        }),
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(12),
            padding_x: Some(12),
            padding_y: Some(10),
            ..NodeStyle::default()
        },
        vec![copy, toggle],
    )
}

fn state_badge(state: MachineState) -> Option<(&'static str, UiTone)> {
    match state {
        MachineState::Active => None,
        MachineState::Draining => Some(("Draining", UiTone::Warning)),
        MachineState::Disabled => Some(("Disabled", UiTone::Muted)),
    }
}

pub(crate) async fn handle_action(
    plugin: &DynaMachineToolsNativePlugin,
    req: UiActionReq,
) -> UiActionRes {
    if req.action_id != ACTION_SET_ROOM_ELIGIBILITY {
        return err_action(format!("unknown action '{}'", req.action_id));
    }
    let Ok(payload) = serde_json::from_value::<SetEligibilityPayload>(req.payload) else {
        return err_action("room_id, enrollment_id and checked are required".to_owned());
    };
    match plugin
        .set_room_eligibility(SetRoomEligibilityReq {
            room_id: payload.room_id,
            enrollment_id: payload.enrollment_id,
            eligible: payload.checked,
        })
        .await
    {
        Ok(res) => UiActionRes {
            ok: true,
            message: None,
            data: serde_json::to_value(res).unwrap_or(Value::Null),
        },
        Err(err) => err_action(err.to_string()),
    }
}

fn err_action(message: String) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message),
        data: Value::Null,
    }
}
