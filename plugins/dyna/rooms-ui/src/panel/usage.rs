use nacho_contracts::ui::{Axis, NodeStyle, TextSize, UiNode, UiTone};
use serde::Deserialize;
use serde_json::json;

use super::nodes;
use crate::host::{Host, call_json};

const PODMAN_SERVICE: &str = "service.runtime.podman";
const MIB: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct BoxStatsRes {
    reading: Option<BoxReading>,
    #[serde(default)]
    pending: bool,
}

#[derive(Deserialize)]
pub(crate) struct BoxReading {
    cpu_used: f64,
    cpu_limit: f64,
    mem_used_bytes: u64,
    mem_limit_bytes: u64,
    disk_used_bytes: Option<u64>,
}

pub(crate) enum Usage {
    Absent,
    Loading,
    Unavailable,
    Reading(BoxReading),
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, session_id: &str) -> Usage {
    let req = json!({ "session_id": session_id, "cached_only": true });
    match call_json::<_, _, BoxStatsRes>(host, PODMAN_SERVICE, "box_stats", &req).await {
        Ok(BoxStatsRes {
            reading: Some(reading),
            ..
        }) => Usage::Reading(reading),
        Ok(BoxStatsRes {
            reading: None,
            pending: true,
        }) => Usage::Loading,
        Ok(BoxStatsRes {
            reading: None,
            pending: false,
        }) => Usage::Absent,
        Err(error) if error.code == "host_unavailable" || error.code == "box_stats_failed" => {
            Usage::Unavailable
        }
        Err(_) => Usage::Absent,
    }
}

pub(crate) fn section(usage: &Usage) -> UiNode {
    let items = match usage {
        Usage::Absent => vec![state_line("Box not running", UiTone::Muted)],
        Usage::Loading => vec![state_line("Box · Loading…", UiTone::Muted)],
        Usage::Unavailable => vec![state_line("Box · Unavailable", UiTone::Muted)],
        Usage::Reading(reading) => {
            let mut items = vec![
                state_line("Box · Awake", UiTone::Success),
                nodes::figure(
                    "Reserved",
                    &format!(
                        "{}m CPU / {}MB",
                        millicores(reading.cpu_limit),
                        mebibytes(reading.mem_limit_bytes)
                    ),
                ),
                meter(
                    "CPU (millicores)",
                    millicores(reading.cpu_used),
                    millicores(reading.cpu_limit),
                ),
                meter(
                    "Memory (MB)",
                    mebibytes(reading.mem_used_bytes),
                    mebibytes(reading.mem_limit_bytes),
                ),
            ];
            if let Some(bytes) = reading.disk_used_bytes {
                items.push(nodes::figure("Disk (box only)", &disk(bytes)));
            }
            items
        }
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            padding_x: Some(8),
            padding_y: Some(4),
            gap: Some(6),
            ..NodeStyle::default()
        },
        items,
    )
}

fn state_line(label: &str, tone: UiTone) -> UiNode {
    nodes::row(
        6,
        vec![
            nodes::icon("cpu", 13, tone),
            nodes::text(label, TextSize::Xs, tone),
        ],
    )
}

fn meter(label: &str, value: u32, max: u32) -> UiNode {
    UiNode::Progress {
        value,
        max,
        label: Some(label.to_owned()),
    }
}

fn millicores(cores: f64) -> u32 {
    (cores * 1000.0).round() as u32
}

fn mebibytes(bytes: u64) -> u32 {
    u32::try_from(bytes / MIB).unwrap_or(u32::MAX)
}

fn disk(bytes: u64) -> String {
    if bytes < 1024 * MIB {
        return format!("{} MB", bytes / MIB);
    }
    format!("{:.1} GB", bytes as f64 / (1024 * MIB) as f64)
}
