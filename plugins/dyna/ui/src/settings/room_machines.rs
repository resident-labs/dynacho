use std::collections::BTreeSet;

use dyna_ui_nodes::{self as nodes, field_group};
use nacho_contracts::ui::{
    Align, Axis, BorderSide, Justify, NodeStyle, SurfaceBg, TextSize, UiActionRes, UiNode, UiTone,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::invalid_action;
use crate::host::{Host, HostError, call_json};
use crate::manifest::{ID, SERVICE};

pub(crate) const ACTION_SET_ELIGIBILITY: &str = "ui.set_room_machine_eligibility";

const MACHINES_SERVICE: &str = "service.machines";
const MACHINE_TOOLS_SERVICE: &str = "service.dyna_machine_tools";
const MACHINES_HELPER: &str =
    "Enrolled machines this room may target with hostexec. Commands still require approval.";

#[derive(Default)]
pub(crate) struct RoomMachinesData {
    pub machines: Vec<MachineRow>,
    pub eligible: BTreeSet<String>,
}

pub(crate) struct MachineRow {
    pub enrollment_id: String,
    pub slug: String,
    pub label: String,
    pub state: String,
    pub user: String,
    pub destination: String,
    pub port: u16,
}

#[derive(Deserialize)]
struct MachinesListRes {
    #[serde(default)]
    machines: Vec<MachineViewItem>,
}

#[derive(Deserialize)]
struct MachineViewItem {
    record: MachineRecordItem,
}

#[derive(Deserialize)]
struct MachineRecordItem {
    enrollment_id: String,
    slug: String,
    label: String,
    state: String,
    exec_ssh: SshProfileItem,
}

#[derive(Deserialize)]
struct SshProfileItem {
    destination: String,
    port: u16,
    user: String,
}

#[derive(Deserialize)]
struct EligibilityListRes {
    #[serde(default)]
    enrollment_ids: Vec<String>,
}

#[derive(Deserialize)]
struct SetEligibilityPayload {
    room_id: String,
    enrollment_id: String,
    checked: bool,
}

pub(crate) async fn load<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomMachinesData, HostError> {
    let listed = match call_json::<_, _, MachinesListRes>(
        host,
        MACHINES_SERVICE,
        "list",
        &Value::Null,
    )
    .await
    {
        Ok(res) => res,
        Err(err) if err.code == "service_not_found" => return Ok(RoomMachinesData::default()),
        Err(err) => return Err(err),
    };
    let machines: Vec<MachineRow> = listed
        .machines
        .into_iter()
        .map(|view| MachineRow {
            enrollment_id: view.record.enrollment_id,
            slug: view.record.slug,
            label: view.record.label,
            state: view.record.state,
            user: view.record.exec_ssh.user,
            destination: view.record.exec_ssh.destination,
            port: view.record.exec_ssh.port,
        })
        .collect();
    if machines.is_empty() {
        return Ok(RoomMachinesData::default());
    }
    let req = json!({ "room_id": room_id });
    let eligible = match call_json::<_, _, EligibilityListRes>(
        host,
        MACHINE_TOOLS_SERVICE,
        "list_room_eligibility",
        &req,
    )
    .await
    {
        Ok(res) => res.enrollment_ids.into_iter().collect(),
        Err(err) if err.code == "service_not_found" => BTreeSet::new(),
        Err(err) => return Err(err),
    };
    Ok(RoomMachinesData { machines, eligible })
}

pub(crate) fn section(
    room_id: &str,
    data: Result<&RoomMachinesData, &HostError>,
) -> UiNode {
    let mut children = vec![nodes::text(MACHINES_HELPER, TextSize::Xs, UiTone::Muted)];
    match data {
        Ok(data) if data.machines.is_empty() => children.push(nodes::text(
            "No machines enrolled yet.",
            TextSize::Xs,
            UiTone::Muted,
        )),
        Ok(data) => children.push(machine_list(room_id, data)),
        Err(err) => children.push(nodes::text(
            format!("Couldn't load machines: {}", err.message),
            TextSize::Xs,
            UiTone::Danger,
        )),
    }
    field_group("Machines", None, nodes::column(8, children), None)
}

fn machine_list(room_id: &str, data: &RoomMachinesData) -> UiNode {
    let mut rows = Vec::new();
    for (idx, machine) in data.machines.iter().enumerate() {
        if idx > 0 {
            rows.push(UiNode::Divider);
        }
        let eligible = data.eligible.contains(&machine.enrollment_id);
        rows.push(machine_row(room_id, machine, eligible));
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

fn machine_row(room_id: &str, machine: &MachineRow, eligible: bool) -> UiNode {
    let mut title_row = vec![nodes::bold(
        machine.label.as_str(),
        TextSize::Sm,
        UiTone::Default,
    )];
    if let Some((badge_label, tone)) = state_badge(&machine.state) {
        title_row.push(nodes::badge(badge_label, tone));
    }
    let subtitle = format!(
        "{} · {}@{}:{}",
        machine.slug, machine.user, machine.destination, machine.port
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
        id: format!("dyna.ui.settings.room-machine.{room_id}.{}", machine.enrollment_id),
        label: None,
        checked: eligible,
        service: SERVICE.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: ACTION_SET_ELIGIBILITY.to_owned(),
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

fn state_badge(state: &str) -> Option<(&'static str, UiTone)> {
    match state {
        "draining" => Some(("Draining", UiTone::Warning)),
        "disabled" => Some(("Disabled", UiTone::Muted)),
        _ => None,
    }
}

pub(crate) async fn set_eligibility<H: Host + ?Sized>(
    host: &H,
    payload: &Value,
) -> Result<UiActionRes, HostError> {
    let Ok(req) = serde_json::from_value::<SetEligibilityPayload>(payload.clone()) else {
        return Ok(invalid_action("room_id, enrollment_id and checked are required"));
    };
    let room_id = req.room_id.trim();
    let enrollment_id = req.enrollment_id.trim();
    if room_id.is_empty() || enrollment_id.is_empty() {
        return Ok(invalid_action("room_id and enrollment_id are required"));
    }
    let body = json!({
        "room_id": room_id,
        "enrollment_id": enrollment_id,
        "eligible": req.checked,
    });
    Ok(
        match call_json::<_, _, Value>(
            host,
            MACHINE_TOOLS_SERVICE,
            "set_room_eligibility",
            &body,
        )
        .await
        {
            Ok(data) => UiActionRes {
                ok: true,
                message: None,
                data,
            },
            Err(err) => invalid_action(&err.message),
        },
    )
}
