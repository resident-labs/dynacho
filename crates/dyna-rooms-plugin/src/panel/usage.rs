use nacho_contracts::runtime::{ComputeState, ComputeStatus};
use nacho_contracts::ui::{TextSize, UiNode, UiTone};
use serde::Deserialize;
use serde_json::json;

use super::nodes;
use crate::host::{Host, call_json};

const PODMAN_SERVICE: &str = "service.runtime.podman";
const MIB: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct BoxStatsRes {
    reading: Option<BoxReading>,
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
    Unavailable,
    Reading(BoxReading),
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, status: &ComputeStatus) -> Usage {
    if status.state != ComputeState::Awake {
        return Usage::Absent;
    }
    let req = json!({ "session_id": &status.session_id });
    match call_json::<_, _, BoxStatsRes>(host, PODMAN_SERVICE, "box_stats", &req).await {
        Ok(BoxStatsRes {
            reading: Some(reading),
        }) => Usage::Reading(reading),
        Ok(BoxStatsRes { reading: None }) => Usage::Absent,
        Err(error) if error.code == "host_unavailable" || error.code == "box_stats_failed" => {
            Usage::Unavailable
        }
        Err(_) => Usage::Absent,
    }
}

pub(crate) fn rows(usage: &Usage) -> Vec<UiNode> {
    match usage {
        Usage::Absent => Vec::new(),
        Usage::Unavailable => vec![nodes::text("Unavailable", TextSize::Xs, UiTone::Muted)],
        Usage::Reading(reading) => {
            let mut rows = vec![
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
                rows.push(nodes::figure("Disk (box only)", &disk(bytes)));
            }
            rows
        }
    }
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
